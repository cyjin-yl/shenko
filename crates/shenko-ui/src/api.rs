//! Honest read-only JSON endpoints behind the WebUI 任务 / 记忆 / 配置 / 自身状态 pages.
//! (single subject timeline / UI), (playground & configuration).
//!
//! These handlers only report state that actually exists on this node. When the
//! store handle has not been wired (main.rs still calls `UiServer::new`), the
//! store-backed endpoints answer `available: false` instead of inventing rows.
//!
//! No secrets are ever returned: `/api/config` reports only boolean key
//! presence and `auth_mode`, never secret values.

use std::path::PathBuf;
use std::sync::Arc;

use axum::{
    Json, Router,
    extract::{Path as AxumPath, Query, State},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

use shenko_store::store::Store;

mod cognitive_documents;
use crate::config_service::CognitiveDocumentViewProvider;
use crate::playground::PlaygroundState;
use crate::config_service::{ConfigApplyRequest, ConfigService, MemoryViewProvider, MemoryViewQuery};
use crate::owner::{OwnerState, claim_installation};
use crate::ws::LiveStatus;

/// Live context-policy facts supplied by the same bootstrap that installs the
/// strategies. `capabilities` is the advertised binding, never inferred.
#[derive(Clone, Default)]
pub struct ContextFacts {
    /// Registry the subject loop actually selects and commits windows through.
    /// None means no live registry was supplied to this reporter.
    pub registry: Option<Arc<shenko_context_policy::PolicyRegistry>>,
    /// Advertised capabilities of the bound model, before output reservation.
    pub capabilities: Option<shenko_broker::request::ProviderCapabilities>,
    /// The same output reservation the subject subtracts from context limits.
    pub reserved_output_tokens: u64,
}

/// Actual provider selection supplied by the production bootstrap. Configured
/// means a provider can be constructed, not that a probe or capacity succeeded.
#[derive(Clone, Debug)]
pub struct InferenceStatus {
    pub model: Option<String>,
    pub configured: bool,
}

impl InferenceStatus {
    pub fn new(model: Option<String>, configured: bool) -> Self {
        Self { model, configured }
    }

    fn model_label(&self) -> &str {
        self.model.as_deref().unwrap_or("not_connected")
    }

    fn capacity(&self) -> &'static str {
        if self.configured {
            "unprobed"
        } else {
            "blocked"
        }
    }
}

/// Shared state for the `/api/*` routes. Every field is optional so the router
/// stays usable in tests and in early deployments with no store attached.
#[derive(Clone, Default)]
pub struct ApiState {
    /// Persistent store for the routes that change it.
    pub store: Option<Arc<Store>>,
    /// The same store for display reads, which must not wait for the subject's
    /// writes; `None` means the task list cannot be read yet.
    pub reads: Option<Arc<Store>>,
    /// Resolved data directory for `/api/config`. Never includes credentials.
    pub data_dir: Option<PathBuf>,
    /// Live Playground registry (shared Arc), so `/api/self` can list the real
    /// artifacts without a second in-memory index. None = not wired yet.
    pub playground: Option<PlaygroundState>,
    /// Real observations about the subject loop and WebSocket clients.
    pub live: Option<Arc<LiveStatus>>,
    /// Provider binding from the same bootstrap that decided whether to start
    /// the subject loop. None means no runtime binding was supplied.
    pub inference: Option<InferenceStatus>,
    /// Live context-policy wiring for `/api/context`. None means installation
    /// state is not observed rather than fabricated strategies.
    pub context: Option<ContextFacts>,
    /// The configuration service (discover/read/preview/apply). None means
    /// the installation exposes no configuration namespaces yet.
    pub config: Option<Arc<ConfigService>>,
    /// Ownership state (claim + authenticated actor). None means the routes
    /// report that ownership is not installed rather than fabricating one.
    pub owner: Option<OwnerState>,
    pub endpoints: Option<Arc<crate::endpoints::Endpoints>>,
    /// Pinned roots from the validated runtime startup, never data-dir guesses.
    pub file_mounts: Option<Arc<crate::files::FileMounts>>,
    /// Other nodes this node syncs with, as the runtime knows them, for the
    /// file view. None means the runtime supplied no node facts.
    pub file_peers: Option<Vec<crate::files::FilePeer>>,
    /// Pluggable memory UI view provider registered by the installed memory
    /// plugin (if any). `None` falls back to `config.memory_view()`, and if
    /// still absent reports `provider: null` honestly.
    pub memory_view: Option<Arc<dyn MemoryViewProvider>>,
    pub cognitive_documents: Option<Arc<dyn CognitiveDocumentViewProvider>>,
    /// Pages of the running plugins; `None` when this host runs no plugins.
    pub lenses: Option<Arc<dyn shenko_types::lens::PluginLenses>>,
}

impl ApiState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_store(mut self, store: Arc<Store>) -> Self {
        self.reads = Some(store.read_view());
        self.store = Some(store);
        self
    }

    pub fn with_data_dir(mut self, data_dir: impl Into<PathBuf>) -> Self {
        self.data_dir = Some(data_dir.into());
        self
    }

    /// Share the Playground registry created in `UiServer::run`.
    pub fn with_playground(mut self, playground: PlaygroundState) -> Self {
        self.playground = Some(playground);
        self
    }

    /// Share the live subject/client facts tracked by the WS layer.
    pub fn with_live(mut self, live: Arc<LiveStatus>) -> Self {
        self.live = Some(live);
        self
    }

    pub fn with_inference(mut self, inference: InferenceStatus) -> Self {
        self.inference = Some(inference);
        self
    }

    /// Wire the same registry and advertised capabilities the subject loop
    /// uses, so `/api/context` can report real installed strategies.
    pub fn with_context(mut self, facts: ContextFacts) -> Self {
        self.context = Some(facts);
        self
    }

    pub fn with_config(mut self, config: Arc<ConfigService>) -> Self {
        self.config = Some(config);
        self
    }

    pub fn with_owner(mut self, owner: OwnerState) -> Self {
        self.owner = Some(owner);
        self
    }

    pub fn with_file_peers(mut self, peers: Vec<crate::files::FilePeer>) -> Self {
        self.file_peers = Some(peers);
        self
    }

    pub fn with_file_mounts(mut self, mounts: Arc<crate::files::FileMounts>) -> Self {
        self.file_mounts = Some(mounts);
        self
    }

    pub fn with_cognitive_documents(mut self, provider: Arc<dyn CognitiveDocumentViewProvider>) -> Self {
        self.cognitive_documents = Some(provider);
        self
    }

    pub fn with_memory_view(mut self, provider: Arc<dyn MemoryViewProvider>) -> Self {
        self.memory_view = Some(provider);
        self
    }
}

/// Mount the JSON API. Registered from [`crate::server::UiServer::run`] so
/// `bin/shenko/src/main.rs` needs no change for the routes themselves.
pub fn router(state: ApiState) -> Router {
    Router::new()
        .route("/api/tasks", get(tasks_handler))
        .route("/api/tasks/{id}/trajectory", get(task_trajectory_handler))
        .route("/api/conversations", get(conversations_handler))
        .route("/api/submissions", get(submissions_handler))
        .route("/api/memory", get(memory_handler))
        .route("/api/memory/documents", get(cognitive_documents::tree))
        .route("/api/memory/documents/read", get(cognitive_documents::read))
        .route("/api/memory/documents/search", get(cognitive_documents::search))
        .route("/api/memory/documents/revisions", get(cognitive_documents::revisions))
        .route("/api/memory/documents/diff", get(cognitive_documents::diff))
        .route("/api/steps", get(steps_handler))
        .route("/api/steps/{id}", get(step_detail_handler))
        .route("/api/config", get(config_handler))
        .route("/api/inference/endpoints", get(crate::endpoints::list).post(crate::endpoints::save))
        .route("/api/inference/endpoints/probe", post(crate::endpoints::probe))
        .route("/api/self", get(self_status_handler))
        .route("/api/subject/reconcile", post(subject_reconcile_handler))
        .route("/api/context", get(context_handler))
        .route("/api/lenses", get(lenses_handler))
        .route("/api/lenses/{plugin}", get(lens_handler))
        .route("/api/config/namespaces", get(config_namespaces_handler))
        .route("/api/config/entries", get(config_entries_handler))
        .route("/api/config/entries/{namespace}/{key}", get(config_entry_handler))
        .route("/api/config/preview", post(config_preview_handler))
        .route("/api/config/apply", post(config_apply_handler))
        .route("/api/config/adoptions/{namespace}/{key}", get(config_adoptions_handler))
        .route("/api/owner/state", get(owner_state_handler))
        .route("/api/owner/claim", post(owner_claim_handler))
        .route("/api/owner/seats/local/attach", post(owner_local_seat_attach_handler))
        .route("/api/playground", get(playground_surface_handler))
        .route(
            "/api/attachments",
            post(upload_attachment_handler).layer(axum::extract::DefaultBodyLimit::max(
                shenko_store::web_attachment::MAX_WEB_ATTACHMENT_BYTES as usize,
            )),
        )
        .route("/api/attachments/{digest}", get(attachment_bytes_handler))
        .route("/api/files/roots", get(file_roots_handler))
        .route("/api/files/list", get(file_list_handler))
        .with_state(state)
}

// ---------------------------------------------------------------------------
// Configuration and ownership.
//
// Discover/read are open to every session. Preview is open: looking at a
// change is never privileged. Apply requires an authenticated actor; whether
// the actor may change a namespace is the handler's decision, not the
// route's. There is no routine approval gate: a durable change receipt is
// the record, adoption by consumers is separately observed.
// ---------------------------------------------------------------------------

#[derive(Default, Deserialize)]
struct SubjectReconcileRequest {
    #[serde(default)]
    reason: Option<String>,
}

const DEFAULT_OPERATOR_RECONCILE_REASON: &str = "operator confirmed original request terminated";

/// `POST /api/subject/reconcile` → owner-authenticated operator reconciliation
/// for a subject step blocked on `DispatchLost` debt. Seals
/// `OperatorReconciled` evidence while keeping the original `Unknown` attempt
/// immutable so the supervised loop may arm a fresh request identity.
async fn subject_reconcile_handler(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, Json<Value>) {
    use axum::http::StatusCode;
    let Some(owner) = state.owner.as_ref() else {
        return (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "code": "OWNER_UNAVAILABLE",
                "error": "ownership is not installed, so operator reconciliation cannot be authenticated",
            })),
        );
    };
    match owner.actor(&headers) {
        Ok(crate::owner::AuthenticatedActor::Owner { .. }) => {}
        Ok(crate::owner::AuthenticatedActor::Participant) => {
            return (
                StatusCode::FORBIDDEN,
                Json(json!({
                    "ok": false,
                    "code": "OWNER_REQUIRED",
                    "error": "operator reconciliation requires owner authentication",
                })),
            );
        }
        Err(error) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({
                    "ok": false,
                    "code": "OWNER_UNAVAILABLE",
                    "error": error.to_string(),
                })),
            );
        }
    }
    let request: SubjectReconcileRequest = if body.iter().all(u8::is_ascii_whitespace) {
        SubjectReconcileRequest::default()
    } else {
        match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(error) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({
                        "ok": false,
                        "code": "INVALID_REQUEST",
                        "error": format!("invalid reconcile payload: {error}"),
                    })),
                );
            }
        }
    };
    let reason = request
        .reason
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or(DEFAULT_OPERATOR_RECONCILE_REASON);
    let Some(store) = state.store.as_ref() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "ok": false,
                "code": "STORE_UNAVAILABLE",
                "error": "subject store is not installed",
            })),
        );
    };
    let agent_id = match local_subject_id(store) {
        Ok(id) => id,
        Err(error) => {
            return (
                StatusCode::CONFLICT,
                Json(json!({
                    "ok": false,
                    "code": "SUBJECT_UNAVAILABLE",
                    "error": error.to_string(),
                })),
            );
        }
    };
    match store.reconcile_subject_dispatch_debt(agent_id, reason) {
        Ok(step) => (
            StatusCode::OK,
            Json(json!({
                "ok": true,
                "step_no": step.step_no,
                "step_id": step.step_id,
                "state": "retry_pending",
                "original_request_id": step.active_request_id,
            })),
        ),
        Err(shenko_types::error::ShenkoError::Conflict(error)) => (
            StatusCode::CONFLICT,
            Json(json!({
                "ok": false,
                "code": "NOT_RECONCILABLE",
                "error": error,
            })),
        ),
        Err(error) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({
                "ok": false,
                "code": "RECONCILE_FAILED",
                "error": error.to_string(),
            })),
        ),
    }
}

/// Publish an owner-authenticated request into the installed native task
/// ledger. This route never probes a pane or owns a separate SeatRuntime.
async fn owner_local_seat_attach_handler(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<shenko_exec_ssh::LocalSeatAttachRequest>,
) -> Json<Value> {
    let Some(owner) = state.owner.as_ref() else {
        return Json(json!({"accepted": false, "code": "OWNER_UNAVAILABLE"}));
    };
    let principal_ref = match owner.actor(&headers) {
        Ok(crate::owner::AuthenticatedActor::Owner { principal_ref }) => principal_ref,
        Ok(crate::owner::AuthenticatedActor::Participant) =>
            return Json(json!({"accepted": false, "code": "OWNER_REQUIRED"})),
        Err(error) => return Json(json!({"accepted": false, "code": "OWNER_UNAVAILABLE", "error":error.to_string()})),
    };
    let available = state.playground.as_ref().and_then(|pg| pg.native())
        .is_some_and(|native| native.has_handler("seat.attach.local", 1));
    match shenko_exec_ssh::admit_owner_local_seat_attachment(
        &owner.store, owner.installation_id, principal_ref, request, available,
    ) {
        Ok(receipt) => Json(receipt),
        Err(error) => Json(json!({"accepted": false, "code": "SEAT_ATTACHMENT_REFUSED", "error":format!("{error:#}")})),
    }
}

/// Work that reads a database or a file. It may wait for seconds on a busy
/// disk and must not hold a thread that serves connections meanwhile.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// `GET /api/config/namespaces` → the installed namespaces and their keys.
async fn config_namespaces_handler(state: State<ApiState>) -> Json<Value> {
    blocking(move || config_namespaces_view(state)).await
}

fn config_namespaces_view(State(state): State<ApiState>) -> Json<Value> {
    match state.config.as_ref() {
        Some(config) => Json(json!({
            "available": true,
            "namespaces": config.discover(),
        })),
        None => Json(json!({ "available": false, "namespaces": [] })),
    }
}

fn compute_adoption_status(
    view: &crate::config_service::ConfigValueView,
) -> &'static str {
    if view.current_value_error.is_some() {
        return "unreadable";
    }
    let Some(entry) = view.entry.as_ref() else {
        return "default";
    };
    if entry.desired_revision == 0 {
        return "default";
    }
    if view.adoptions.is_empty() {
        return "pending";
    }
    if view
        .adoptions
        .iter()
        .all(|adoption| adoption.adopted_revision == entry.desired_revision)
    {
        "adopted"
    } else {
        "diverged"
    }
}

fn build_config_entries(config: &ConfigService) -> Vec<Value> {
    let mut entries = Vec::new();
    for namespace in config.discover() {
        for key in &namespace.logical_keys {
            let key_schema = namespace.keys.iter().find(|k| k.key == *key);
            let application = key_schema
                .and_then(|k| k.application)
                .unwrap_or(namespace.application);
            let consumers = config.consumers_for(&namespace.namespace, key);
            match config.read(&namespace.namespace, key) {
                Ok(view) => {
                    let adoption_status = compute_adoption_status(&view);
                    let effective_value = view.current_value.clone();
                    entries.push(json!({
                        "namespace": &namespace.namespace,
                        "logical_key": key,
                        "category": &namespace.category,
                        "namespace_title": &namespace.title,
                        "namespace_description": &namespace.description,
                        "application": application,
                        "schema": key_schema,
                        "consumers": consumers,
                        "entry": view.entry,
                        "desired_value": view.desired_value,
                        "current_value": view.current_value,
                        "effective_value": effective_value,
                        "current_value_error": view.current_value_error,
                        "adoptions": view.adoptions,
                        "adoption_status": adoption_status,
                        "interrupted_change": view.interrupted_change,
                    }));
                }
                Err(error) => entries.push(json!({
                    "namespace": &namespace.namespace,
                    "logical_key": key,
                    "category": &namespace.category,
                    "namespace_title": &namespace.title,
                    "namespace_description": &namespace.description,
                    "application": application,
                    "schema": key_schema,
                    "consumers": consumers,
                    "adoption_status": "unreadable",
                    "code": error.code(),
                    "error": error.to_string(),
                })),
            }
        }
    }
    entries
}

/// `GET /api/config/entries` — every registered key with its saved desired
/// revision, the value each consumer actually runs, its plugin-declared schema,
/// and its adoption rows.
///
/// The panel reads this projection; it holds the same facts the conversation
/// path gets from `config.manage`, not a second configuration source. A
/// consumer that cannot report its value is `null`, never the requested value.
async fn config_entries_handler(state: State<ApiState>) -> Json<Value> {
    blocking(move || config_entries_view(state)).await
}

fn config_entries_view(State(state): State<ApiState>) -> Json<Value> {
    let Some(config) = state.config.as_ref() else {
        return Json(json!({ "available": false, "entries": [] }));
    };
    Json(json!({ "available": true, "entries": build_config_entries(config) }))
}

async fn config_entry_handler(state: State<ApiState>, path: AxumPath<(String, String)>) -> Json<Value> {
    blocking(move || config_entry_view(state, path)).await
}

fn config_entry_view(
    State(state): State<ApiState>,
    AxumPath((namespace, key)): AxumPath<(String, String)>,
) -> Json<Value> {
    let Some(config) = state.config.as_ref() else {
        return Json(json!({ "available": false, "error": "CONFIG_INTERNAL: configuration service not installed" }));
    };
    let descriptor = config
        .discover()
        .into_iter()
        .find(|ns| ns.namespace == namespace);
    let schema = descriptor
        .as_ref()
        .and_then(|ns| ns.keys.iter().find(|k| k.key == key).cloned());
    let consumers = config.consumers_for(&namespace, &key);
    match config.read(&namespace, &key) {
        Ok(view) => {
            let adoption_status = compute_adoption_status(&view);
            Json(json!({
                "available": true,
                "schema": schema,
                "consumers": consumers,
                "adoption_status": adoption_status,
                "entry": view,
            }))
        }
        Err(error) => Json(json!({ "available": true, "accepted": false, "code": error.code(), "error": error.to_string() })),
    }
}

/// The body a panel may send. It carries no actor: the actor is derived from
/// the request's credentials, because a client that names its own actor is
/// not authenticated as it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigPanelRequest {
    namespace: String,
    logical_key: String,
    desired: Value,
    /// The panel's own intent identity. Re-submitting the same intent after a
    /// lost response resolves the original change instead of a second one.
    origin_identity: String,
    expected_base_revision: Option<u64>,
    coordinating_task_id: Option<shenko_types::ids::EntityId>,
}

async fn config_preview_handler(
    State(state): State<ApiState>,
    Json(request): Json<ConfigPanelRequest>,
) -> Json<Value> {
    let Some(config) = state.config.as_ref() else {
        return Json(json!({ "available": false, "error": "CONFIG_INTERNAL: configuration service not installed" }));
    };
    match config.preview(&request.namespace, &request.logical_key, request.desired, request.expected_base_revision) {
        Ok(preview) => Json(json!({ "available": true, "accepted": true, "preview": preview })),
        Err(error) => Json(json!({ "available": true, "accepted": false, "code": error.code(), "error": error.to_string() })),
    }
}

async fn config_apply_handler(
    State(state): State<ApiState>,
    headers: axum::http::HeaderMap,
    Json(request): Json<ConfigPanelRequest>,
) -> Json<Value> {
    let Some(config) = state.config.as_ref() else {
        return Json(json!({ "available": false, "error": "CONFIG_INTERNAL: configuration service not installed" }));
    };
    // The actor is resolved from the request's credentials, never from a body
    // field: only an authenticated owner principal may carry a panel change.
    // The subject's own changes arrive through its delegated `config.manage`
    // task, which derives the subject actor from that task.
    let Some(owner) = state.owner.as_ref() else {
        return Json(json!({ "available": true, "accepted": false, "code": "CONFIG_DENIED",
            "error": "CONFIG_DENIED: ownership is not installed, so no panel change can be authenticated" }));
    };
    let actor = match owner.actor(&headers) {
        Ok(crate::owner::AuthenticatedActor::Owner { principal_ref }) =>
            crate::config_service::ConfigActor::Owner { principal_ref },
        Ok(crate::owner::AuthenticatedActor::Participant) =>
            return Json(json!({ "available": true, "accepted": false, "code": "CONFIG_DENIED",
                "error": "CONFIG_DENIED: a panel configuration change requires owner authentication" })),
        Err(error) => return Json(json!({ "available": true, "accepted": false, "code": "CONFIG_DENIED", "error": error.to_string() })),
    };
    let request = ConfigApplyRequest {
        namespace: request.namespace,
        logical_key: request.logical_key,
        origin_identity: request.origin_identity,
        actor,
        desired: request.desired,
        expected_base_revision: request.expected_base_revision,
        coordinating_task_id: request.coordinating_task_id,
    };
    match config.apply(request) {
        Ok(result) => Json(json!({
            "available": true,
            "accepted": true,
            "replayed": result.replayed,
            "change": result.change,
        })),
        Err(error) => Json(json!({ "available": true, "accepted": false, "code": error.code(), "error": error.to_string() })),
    }
}

async fn config_adoptions_handler(state: State<ApiState>, path: AxumPath<(String, String)>) -> Json<Value> {
    blocking(move || config_adoptions_view(state, path)).await
}

fn config_adoptions_view(
    State(state): State<ApiState>,
    AxumPath((namespace, key)): AxumPath<(String, String)>,
) -> Json<Value> {
    let Some(config) = state.config.as_ref() else {
        return Json(json!({ "available": false, "error": "CONFIG_INTERNAL: configuration service not installed" }));
    };
    match config.adoption_state(&namespace, &key) {
        Ok(adoptions) => Json(json!({ "available": true, "adoptions": adoptions })),
        Err(error) => Json(json!({ "available": true, "accepted": false, "code": error.code(), "error": error.to_string() })),
    }
}

/// `GET /api/owner/state` → whether the installation has an owner and
/// whether a claim capability is still pending. No credential material is
/// ever included.
async fn owner_state_handler(state: State<ApiState>) -> Json<Value> {
    blocking(move || owner_state_view(state)).await
}

fn owner_state_view(State(state): State<ApiState>) -> Json<Value> {
    let Some(owner) = state.owner.as_ref() else {
        return Json(json!({ "available": false }));
    };
    let status = (|| -> anyhow::Result<(bool, bool)> {
        let claimed = owner.store.owner_grant(owner.installation_id)?.is_some();
        let claim_pending = !claimed
            && crate::owner::load_claim_capability(&owner.data_dir, owner.installation_id)?.is_some();
        Ok((claimed, claim_pending))
    })();
    let (claimed, claim_pending) = match status {
        Ok(status) => status,
        Err(error) => return Json(json!({ "available": true, "error": error.to_string() })),
    };
    Json(json!({
        "available": true,
        "installation_id": owner.installation_id,
        "claimed": claimed,
        "claim_pending": claim_pending,
    }))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ClaimRequest {
    capability: String,
}

/// `POST /api/owner/claim` → the first recognized human presents the install
/// capability; the response carries the admin bearer exactly once.
async fn owner_claim_handler(State(state): State<ApiState>, Json(request): Json<ClaimRequest>) -> Json<Value> {
    let Some(owner) = state.owner.as_ref() else {
        return Json(json!({ "available": false, "error": "ownership is not installed" }));
    };
    match claim_installation(&owner.store, &owner.data_dir, owner.installation_id, &request.capability) {
        Ok(response) => {
            let status = if response.outcome == "granted" { "granted" } else { &response.outcome };
            Json(json!({ "available": true, "outcome": status, "response": response }))
        }
        Err(error) => Json(json!({ "available": true, "outcome": "error", "error": error.to_string() })),
    }
}

/// `GET /api/playground` → the Proto-UI playground surface projection: the
/// enumerable roots, every artifact with its durable record and its committed
/// head. The frontend renders this as a Proto-UI view, not a second page.
async fn playground_surface_handler(state: State<ApiState>) -> Json<Value> {
    blocking(move || playground_surface_view(state)).await
}

fn playground_surface_view(State(state): State<ApiState>) -> Json<Value> {
    let Some(playground) = state.playground.as_ref() else {
        return Json(json!({ "available": false }));
    };
    let versions = match playground.list() {
        Ok(versions) => versions,
        Err(error) => return Json(json!({"available": false, "error": error.to_string()})),
    };
    let artifacts = versions.into_iter().map(|version| -> anyhow::Result<Value> {
        let durable = playground.durable_record(version.artifact_id)?;
        // the default projection of a revision chain is a fact
        // pair — the newest revision and when it was written. How many *older* versions the default view shows is the
        // installed taste macro's decision, so this surface does not derive
        // it: the projection is reported as omitted until a taste disclosure
        // (`Disclosure::project_json`) is supplied by its owner. The bytes of
        // every version stay behind the explicit `/playground/{id}/versions`
        // read.
        Ok(json!({
            "artifact_id": version.artifact_id,
            "title": version.title,
            "mime": version.mime,
            "revision": version.revision,
            "parent_revision": version.parent_revision,
            "updated_at": version.updated_at,
            "latest_committed_at": version.updated_at,
            "revision_projection": {
                "state": "omitted",
                "reason": "no installed taste disclosure projection was applied to this surface",
            },
            "backend": version.backend.is_some(),
            "lifecycle": durable.as_ref().map(|record| record.lifecycle.clone()),
            "record": durable,
        }))
    }).collect::<anyhow::Result<Vec<_>>>();
    let artifacts = match artifacts {
        Ok(artifacts) => artifacts,
        Err(error) => return Json(json!({"available": false, "error": error.to_string()})),
    };
    let roots = match playground.roots() {
        Ok(roots) => roots,
        Err(error) => return Json(json!({"available": false, "error": error.to_string()})),
    };
    // The playground surface also lists the registered configuration
    // namespaces: an artifact's settings are managed through the same
    // configuration service as every other setting, not through a private
    // per-artifact panel.
    let namespaces = state
        .config
        .as_ref()
        .map(|config| config.discover())
        .unwrap_or_default();
    Json(json!({
        "available": true,
        "roots": roots,
        "artifacts": artifacts,
        "namespaces": namespaces,
    }))
}

#[derive(Debug, Deserialize)]
struct TasksQuery {
    limit: Option<usize>,
}

/// `/api/context` page bounds: `limit` bounds the metadata page (default 50,
/// clamped 1–200); `before` requests windows strictly below that generation.
#[derive(Debug, Deserialize)]
struct ContextQuery {
    limit: Option<usize>,
    before: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubmissionsQuery {
    limit: Option<usize>,
    before_seq: Option<u64>,
    before_id: Option<String>,
}

fn local_subject_id(store: &shenko_store::Store) -> anyhow::Result<shenko_types::ids::EntityId> {
    store.get_existing_agent_id()?.ok_or_else(|| anyhow::anyhow!("subject is not initialized"))
}

/// Durable owner inputs use the same bounded metadata-page convention as
/// `/api/context`: newest first, with an explicit strictly-older cursor.
async fn submissions_handler(
    State(state): State<ApiState>,
    Query(query): Query<SubmissionsQuery>,
) -> Result<Json<Value>, (axum::http::StatusCode, Json<Value>)> {
    let before = match (query.before_seq, query.before_id) {
        (None, None) => None,
        (Some(seq), Some(submission_id)) if !submission_id.is_empty() =>
            Some(shenko_store::web_input::WebSubmissionCursor { seq, submission_id }),
        _ => return Err((axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"available": false, "note": "历史游标需要完整的序号和提交 ID"})))),
    };
    let Some(store) = state.reads.clone() else {
        return Ok(Json(json!({"available": false, "items": [], "note": "持久输入服务尚未接入"})));
    };
    let limit = query.limit
        .unwrap_or_else(|| crate::config_namespaces::page_limit(state.config.as_ref()))
        .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT);
    let history = tokio::task::spawn_blocking(move || {
        local_subject_id(&store).and_then(|subject| crate::input::WebInputService::history(&store, subject, before.as_ref(), limit))
    }).await.map_err(|error| (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"available": false, "note": error.to_string()}))))?;
    Ok(match history {
        Ok(page) => Json(json!({
            "available": true, "subject_id": page.subject_id, "items": page.items,
            "total": page.total, "has_older": page.has_older, "next_before": page.next_before,
        })),
        Err(error) => Json(json!({"available": false, "items": [], "note": format!("输入历史读取失败: {error}")})),
    })
}

/// `GET /api/tasks` 返回主体、最近一页、所有委派及页外祖先。
/// Empty table → `items: []`; no store handle → `available: false`.
async fn tasks_handler(
    State(state): State<ApiState>,
    Query(query): Query<TasksQuery>,
) -> Json<Value> {
    // The default page bound is a live setting of this consumer
    // (`shenko.ui/page_limit`); an explicit `?limit=` still wins.
    let limit = query
        .limit
        .unwrap_or_else(|| crate::config_namespaces::page_limit(state.config.as_ref()))
        .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT);
    match state.reads.clone() {
        Some(store) => match tokio::task::spawn_blocking(move || {
            local_subject_id(&store).and_then(|agent| {
                store.list_task_summaries_with_delegations(agent, limit).map(|items| (agent, items))
            })
        }).await.unwrap_or_else(|error| Err(anyhow::anyhow!("task read did not complete: {error}"))) {
            Ok((agent, items)) => Json(json!({
                "available": true, "subject_id": agent, "delegations_complete": true, "items": items,
            })),
            Err(e) => Json(json!({
                "available": false,
                "items": [],
                "note": format!("任务读取失败: {e}"),
            })),
        },
        None => Json(json!({
            "available": false,
            "items": [],
            "note": "store 尚未接入 UI server (UiServer::with_store)",
        })),
    }
}

/// `GET /api/tasks/{id}/trajectory` — one task's trajectory from ledger facts
/// only: its row, the tasks it owns, and each operation with the normalized
/// record its final evidence sealed.
async fn task_trajectory_handler(state: State<ApiState>, path: axum::extract::Path<String>) -> axum::response::Response {
    blocking(move || task_trajectory_view(state, path)).await
}

fn task_trajectory_view(
    State(state): State<ApiState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(store) = state.reads.as_ref() else {
        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "store 尚未接入 UI server" }))).into_response();
    };
    let Ok(task_id) = id.parse::<shenko_types::ids::EntityId>() else {
        return (axum::http::StatusCode::BAD_REQUEST, Json(json!({ "error": "invalid task id" }))).into_response();
    };
    match local_subject_id(store).and_then(|agent| store.task_trajectory(agent, task_id)) {
        Ok(Some(trajectory)) => Json(json!(trajectory)).into_response(),
        Ok(None) => (axum::http::StatusCode::NOT_FOUND, Json(json!({ "error": "task not found" }))).into_response(),
        Err(error) => (axum::http::StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": error.to_string() }))).into_response(),
    }
}

/// `GET /api/conversations` — channel conversations (groups and direct chats)
/// in both directions from the subject's own records. An unchanged view answers
/// `304` before any message is read.
async fn conversations_handler(
    State(state): State<ApiState>,
    request: axum::http::HeaderMap,
) -> axum::response::Response {
    use axum::{http::{StatusCode, header}, response::IntoResponse};
    let Some(store) = state.reads.clone() else {
        return Json(json!({ "available": false, "messages": [], "note": "store 尚未接入 UI server" })).into_response();
    };
    tokio::task::spawn_blocking(move || -> anyhow::Result<axum::response::Response> {
        let agent = local_subject_id(&store)?;
        let tag = format!("\"{}\"", store.conversation_validator(agent)?);
        let validator = [(header::ETAG, tag.as_str()), (header::CACHE_CONTROL, "no-cache")];
        if crate::routes::holds_validator(&request, &tag) {
            return Ok((StatusCode::NOT_MODIFIED, validator).into_response());
        }
        let messages = store.channel_conversation_messages(agent, 600)?;
        // Absent attachment bytes can return without a new revision.
        let bytes_absent = messages.iter().flat_map(|message| &message.parts).any(|part| matches!(part,
            shenko_store::trajectory::ConversationPart::Unavailable { bytes_absent: true, .. }));
        let view = Json(json!({ "available": true, "messages": messages }));
        Ok(if bytes_absent { view.into_response() } else { (validator, view).into_response() })
    }).await.unwrap_or_else(|error| Err(error.into())).unwrap_or_else(|error|
        Json(json!({ "available": false, "messages": [], "note": format!("会话读取失败: {error}") })).into_response())
}

#[derive(Debug, Default, Deserialize)]
struct MemoryQuery {
    q: Option<String>,
    query: Option<String>,
    scope: Option<String>,
    kind: Option<String>,
    state: Option<String>,
    include_retired: Option<bool>,
    limit: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
struct StepsQuery {
    limit: Option<usize>,
    #[serde(default)]
    summary: bool,
}

fn split_csv(input: Option<&str>) -> Vec<String> {
    input
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `GET /api/memory` — plugin-agnostic memory projection.
///
/// Entries come strictly from the registered [`MemoryViewProvider`] plugin
/// (never hardcoding Git or any concrete memory backend inside `shenko-ui`),
/// alongside the subject ledger's durable `memory_intents`. When no memory
/// plugin is installed, `provider` is `null` and `note` says so honestly.
async fn memory_handler(state: State<ApiState>, query: Query<MemoryQuery>) -> Json<Value> {
    blocking(move || memory_view(state, query)).await
}

fn memory_view(
    State(state): State<ApiState>,
    Query(query): Query<MemoryQuery>,
) -> Json<Value> {
    let Some(store) = state.reads.as_ref() else {
        return Json(json!({
            "available": false,
            "provider": Value::Null,
            "counts": Value::Null,
            "items": [],
            "intents": [],
            "note": "store 尚未接入 UI server (UiServer::with_store)",
        }));
    };
    let agent_id = match local_subject_id(store) {
        Ok(id) => id,
        Err(error) => {
            return Json(json!({
                "available": false,
                "provider": Value::Null,
                "counts": Value::Null,
                "items": [],
                "intents": [],
                "note": format!("记忆读取失败: {error}"),
            }));
        }
    };
    let limit = query
        .limit
        .unwrap_or_else(|| crate::config_namespaces::page_limit(state.config.as_ref()))
        .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT);
    let scopes = split_csv(query.scope.as_deref());
    let kinds = split_csv(query.kind.as_deref());
    let intent_states = split_csv(query.state.as_deref());
    let intents = match store.list_memory_intents(agent_id, &intent_states, &scopes, limit) {
        Ok(intents) => intents,
        Err(error) => {
            return Json(json!({
                "available": false,
                "provider": Value::Null,
                "counts": Value::Null,
                "items": [],
                "intents": [],
                "note": format!("记忆意图读取失败: {error}"),
            }));
        }
    };
    let ledger_counts = store.memory_summary_counts(agent_id).unwrap_or_default();
    let provider = state
        .memory_view
        .clone()
        .or_else(|| state.config.as_ref().and_then(|config| config.memory_view()));
    let Some(provider) = provider else {
        return Json(json!({
            "available": true,
            "agent_id": agent_id.to_string(),
            "provider": Value::Null,
            "counts": {
                "live_entries": 0,
                "retired_entries": 0,
                "intents_accepted": ledger_counts.intents_accepted,
                "intents_committed": ledger_counts.intents_committed,
                "intents_conflicted": ledger_counts.intents_conflicted,
                "intents_failed": ledger_counts.intents_failed,
            },
            "items": [],
            "intents": intents,
            "note": "未安装记忆插件",
        }));
    };
    let descriptor = provider.descriptor();
    let view_query = MemoryViewQuery {
        text: query.q.or(query.query).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()),
        scopes,
        kinds,
        include_retired: query.include_retired.unwrap_or(false),
        limit,
    };
    match provider.query(agent_id, &view_query) {
        Ok(result) => Json(json!({
            "available": true,
            "agent_id": agent_id.to_string(),
            "provider": descriptor,
            "counts": {
                "live_entries": result.counts.live_entries,
                "retired_entries": result.counts.retired_entries,
                "intents_accepted": ledger_counts.intents_accepted,
                "intents_committed": ledger_counts.intents_committed,
                "intents_conflicted": ledger_counts.intents_conflicted,
                "intents_failed": ledger_counts.intents_failed,
            },
            "items": result.items,
            "intents": intents,
            "note": Value::Null,
        })),
        Err(error) => Json(json!({
            "available": false,
            "agent_id": agent_id.to_string(),
            "provider": descriptor,
            "counts": Value::Null,
            "items": [],
            "intents": intents,
            "note": format!("记忆插件读取失败: {error}"),
        })),
    }
}

fn project_step_inspect(mut step: shenko_store::trajectory::StepInspect) -> shenko_store::trajectory::StepInspect {
    // Pre-index seals can still show the original bytes on either side of the exact protocol literals.
    if let Some(first) = step.system_prompts.first()
        && first.kind == "system_prompt" && first.inserted_by.is_none()
        && let Some((role, rules, grammar, protocol)) = shenko_subject::output::historical_protocol_ranges(&first.text)
    {
        let mut start = 0;
        let sections = [(role, "主体角色"), (rules, "控制行语法"),
            (grammar, "回复通道"), (protocol, "动作协议"),
            (first.text.len(), "其他系统材料（旧记录无逐段来源）")];
        let mut entries = Vec::new();
        for (end, label) in sections {
            if start < end {
                entries.push(shenko_store::trajectory::StepSystemPrompt { kind: "system_prompt".into(),
                    label: label.into(), text: first.text[start..end].into(), inserted_by: None,
                    reason: (start == 0).then(|| "旧记录保留了角色原文，未记录选中的角色单元或内置回退。".into()) });
                start = end;
            }
        }
        step.system_prompts.splice(..1, entries);
    }
    step
}

/// `GET /api/steps` — recent subject steps across active branch lineage with
/// persisted timestamps, verbatim reasoning (separate from prose), S0 inputs /
/// system prompts (with `inserted_by`/`reason` provenance), structured controls,
/// and runtime errors.
async fn steps_handler(
    State(state): State<ApiState>,
    Query(query): Query<StepsQuery>,
) -> Json<Value> {
    match tokio::task::spawn_blocking(move || steps_view(&state, query)).await {
        Ok(view) => view,
        Err(error) => Json(json!({"available": false, "items": [], "note": error.to_string()})),
    }
}

fn steps_view(state: &ApiState, query: StepsQuery) -> Json<Value> {
    let Some(store) = state.reads.as_ref() else {
        return Json(json!({
            "available": false,
            "items": [],
            "runtime_errors": [],
            "note": "store 尚未接入 UI server",
        }));
    };
    let limit = query
        .limit
        .unwrap_or_else(|| crate::config_namespaces::page_limit(state.config.as_ref()))
        .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT);
    let agent_id = match local_subject_id(store) {
        Ok(id) => id,
        Err(error) => {
            return Json(json!({
                "available": false,
                "items": [],
                "runtime_errors": [],
                "note": format!("步骤读取失败: {error}"),
            }));
        }
    };
    let cumulative_step_no = store.cumulative_committed_step_no(agent_id).unwrap_or(0);
    let runtime_errors = store.recent_runtime_errors(agent_id, 30).unwrap_or_default();
    if query.summary {
        match store.list_step_chronology(agent_id, limit) {
            Ok(projected) => {
                return Json(json!({
                    "available": true,
                    "agent_id": agent_id.to_string(),
                    "cumulative_step_no": cumulative_step_no,
                    "items": projected,
                    "runtime_errors": runtime_errors,
                }));
            }
            Err(error) => {
                return Json(json!({
                    "available": false,
                    "items": [],
                    "runtime_errors": runtime_errors,
                    "note": format!("步骤检查读取失败: {error}"),
                }));
            }
        }
    }
    match store.list_step_inspects(agent_id, limit) {
        Ok(raw_items) => {
            let reasoning_summary = summarize_step_reasoning_page(&raw_items);
            let projected: Result<Vec<Value>, serde_json::Error> = raw_items
                .into_iter()
                .map(project_step_inspect)
                .map(serde_json::to_value)
                .collect();
            match projected {
                Ok(items) => Json(json!({
                    "available": true,
                    "agent_id": agent_id.to_string(),
                    "cumulative_step_no": cumulative_step_no,
                    "items": items,
                    "reasoning_summary": reasoning_summary,
                    "runtime_errors": runtime_errors,
                })),
                Err(error) => Json(json!({
                    "available": false,
                    "items": [],
                    "runtime_errors": runtime_errors,
                    "note": format!("步骤检查读取失败: {error}"),
                })),
            }
        }
        Err(error) => Json(json!({
            "available": false,
            "items": [],
            "runtime_errors": runtime_errors,
            "note": format!("步骤检查读取失败: {error}"),
        })),
    }
}

/// Bounded page-level reasoning summary computed purely over the already-fetched
/// `StepInspect` slice (zero extra SQLite queries, zero full-table scans).
///
/// Only committed steps with a readable outcome (`Present`, `ProviderEmpty`,
/// `ProviderAbsent`) enter the observable empty-reasoning denominators; steps
/// with `OutcomeMissing` or `OutcomeOversized` are reported separately under
/// `committed_outcome_unreadable` so undecodable outcomes never inflate the
/// empty-reasoning rate.
fn summarize_step_reasoning_page(items: &[shenko_store::trajectory::StepInspect]) -> Value {
    use shenko_types::subject::ReasoningStatus;

    let mut committed_steps = 0usize;
    let mut committed_observable_steps = 0usize;
    let mut committed_outcome_unreadable = 0usize;
    let mut committed_with_reasoning = 0usize;
    let mut committed_empty_reasoning = 0usize;
    let mut tool_calls_steps = 0usize;
    let mut tool_calls_empty_reasoning = 0usize;
    let mut status_counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();
    let mut source_counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();

    for step in items {
        *status_counts.entry(step.reasoning_status.as_str()).or_insert(0) += 1;
        *source_counts.entry(step.reasoning_source.as_str()).or_insert(0) += 1;
        if step.state == "committed" {
            committed_steps += 1;
            let is_tool_calls = matches!(
                step.stop_reason.as_deref(),
                Some("tool_calls" | "tool_use" | "function_call")
            );
            match step.reasoning_status {
                ReasoningStatus::Present => {
                    committed_observable_steps += 1;
                    committed_with_reasoning += 1;
                    if is_tool_calls {
                        tool_calls_steps += 1;
                    }
                }
                ReasoningStatus::ProviderEmpty | ReasoningStatus::ProviderAbsent => {
                    committed_observable_steps += 1;
                    committed_empty_reasoning += 1;
                    if is_tool_calls {
                        tool_calls_steps += 1;
                        tool_calls_empty_reasoning += 1;
                    }
                }
                ReasoningStatus::OutcomeMissing | ReasoningStatus::OutcomeOversized => {
                    committed_outcome_unreadable += 1;
                }
            }
        }
    }

    let committed_empty_rate = if committed_observable_steps == 0 {
        0.0
    } else {
        committed_empty_reasoning as f64 / committed_observable_steps as f64
    };
    let tool_calls_empty_rate = if tool_calls_steps == 0 {
        0.0
    } else {
        tool_calls_empty_reasoning as f64 / tool_calls_steps as f64
    };

    json!({
        "window_only": true,
        "steps_in_page": items.len(),
        "committed_steps": committed_steps,
        "committed_observable_steps": committed_observable_steps,
        "committed_outcome_unreadable": committed_outcome_unreadable,
        "committed_with_reasoning": committed_with_reasoning,
        "committed_empty_reasoning": committed_empty_reasoning,
        "committed_empty_reasoning_rate": committed_empty_rate,
        "tool_calls_steps": tool_calls_steps,
        "tool_calls_empty_reasoning": tool_calls_empty_reasoning,
        "tool_calls_empty_reasoning_rate": tool_calls_empty_rate,
        "status_counts": status_counts,
        "source_counts": source_counts,
    })
}

/// `GET /api/steps/{id}` — detailed inspect projection for a single subject step.
async fn step_detail_handler(
    State(state): State<ApiState>,
    AxumPath(id): AxumPath<String>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let Some(store) = state.reads.as_ref() else {
        return (
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "available": false, "error": "store 尚未接入 UI server" })),
        )
            .into_response();
    };
    let Ok(step_id) = id.parse::<shenko_types::ids::EntityId>() else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({ "available": false, "error": "invalid step id" })),
        )
            .into_response();
    };
    let store = Arc::clone(store);
    let detail = tokio::task::spawn_blocking(move || {
        local_subject_id(&store).and_then(|agent| store.step_inspect(agent, step_id))
            .map(|step| step.map(project_step_inspect))
    }).await.map_err(anyhow::Error::from).and_then(|result| result);
    match detail {
        Ok(Some(projected)) => {
            Json(json!({ "available": true, "step": projected })).into_response()
        }
        Ok(None) => (
            axum::http::StatusCode::NOT_FOUND,
            Json(json!({ "available": true, "error": "step not found" })),
        )
            .into_response(),
        Err(error) => (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "available": false, "error": error.to_string() })),
        )
            .into_response(),
    }
}

/// Resolved configuration shared by `/api/config` and `/api/self`.
struct ConfigValues {
    model: String,
    data_dir: Option<String>,
    api_key_configured: bool,
    auth_mode: &'static str,
    generation: String,
    model_configured: Option<bool>,
    inference_capacity: &'static str,
}

fn config_values(state: &ApiState) -> ConfigValues {
    // Only presence is reported; key values are never read into a response.
    let api_key_configured = [
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "SHENKO_API_KEY",
        "GEMINI_API_KEY",
        "DEEPSEEK_API_KEY",
        "OPENROUTER_API_KEY",
    ]
    .iter()
    .any(|var| std::env::var(var).ok().is_some_and(|v| !v.trim().is_empty()));
    let local_model_env = std::env::var("SHENKO_USE_LOCAL_MODEL")
        .ok()
        .is_some_and(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        || std::env::var("SHENKO_LOCAL_MODEL_URL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
    // Only an explicit binding is evidence. An API key's presence does not
    // prove a model, provider, online state, or effective sampling profile.
    let inference = state.inference.as_ref();
    let model_configured = inference.map(|binding| binding.configured);
    let auth_mode = if local_model_env {
        "local_model"
    } else if api_key_configured {
        "api_key"
    } else if model_configured == Some(false) {
        "unconfigured"
    } else {
        "unknown"
    };
    let data_dir = state
        .data_dir
        .clone()
        .or_else(|| std::env::var_os("SHENKO_DATA_DIR").map(PathBuf::from))
        .map(|p| p.display().to_string());
    let generation = std::env::var("SHENKO_GENERATION").unwrap_or_else(|_| "unknown".to_string());
    ConfigValues {
        model: inference.map(InferenceStatus::model_label).unwrap_or("unknown").into(),
        data_dir,
        api_key_configured,
        auth_mode,
        generation,
        model_configured,
        inference_capacity: inference.map(InferenceStatus::capacity).unwrap_or("unknown"),
    }
}

/// `GET /api/config` reports the actual binding, plugin-declared namespaces
/// with typed JSON Schemas, and current/desired/adopted entries. Secrets are
/// reduced to a boolean and `auth_mode`.
async fn config_handler(state: State<ApiState>) -> Json<Value> {
    blocking(move || config_view(state)).await
}

fn config_view(State(state): State<ApiState>) -> Json<Value> {
    let values = config_values(&state);
    let (available, namespaces, entries) = match state.config.as_ref() {
        Some(config) => (true, config.discover(), build_config_entries(config)),
        None => (false, Vec::new(), Vec::new()),
    };
    Json(json!({
        "available": available,
        "model": values.model,
        "data_dir": values.data_dir,
        "generation": values.generation,
        "api_key_configured": values.api_key_configured,
        "auth_mode": values.auth_mode,
        "model_configured": values.model_configured,
        "inference_capacity": values.inference_capacity,
        "namespaces": namespaces,
        "entries": entries,
    }))
}

/// `GET /api/self` → honest node/self status for the new WebUI.
///
/// Known today:
/// - `connected_clients`: counted live by the WS handler;
/// - `step`: the step number of the last committed thought observed on the
///   subject outbox (the outbox is published only after the S1 commit, so the
///   number is always a durably committed step). TODO: the newest *committed*
///   step is not exposed to the UI crate; when it is, report that instead.
/// - `artifacts`: the real Playground registry, if it was wired.
///
/// Unknown values are `null`, never invented. The local host is the only
/// device this node actually knows about; scheduled/interval activities do not
/// exist yet, so `activities` is empty.
async fn self_status_handler(state: State<ApiState>) -> Json<Value> {
    blocking(move || self_status_view(state)).await
}

fn self_status_view(State(state): State<ApiState>) -> Json<Value> {
    let values = config_values(&state);
    // Recent output is not evidence of current thinking or idleness.
    let blocked_state = state.live.as_ref().and_then(|live| live.subject_blocked_state());
    let blocked_reason = blocked_state.as_ref().map(|state| state.summary.clone());
    let status = if values.model_configured == Some(false) || blocked_reason.is_some() { "blocked" } else { "unknown" };
    let connected_clients = state.live.as_ref().map(|live| live.connections());
    let step = state.live.as_ref().and_then(|live| live.last_step());
    let last_outbox_observed_at = state
        .live
        .as_ref()
        .and_then(|live| live.last_outbox_observed_at());
    let outbox_wired = state.live.as_ref().is_some_and(|live| live.is_wired());

    let (artifacts, artifacts_error) = match state.playground.as_ref() {
        Some(playground) => match playground.list() {
            Ok(records) => (Some(records.into_iter().map(|record| json!({
                "id": record.artifact_id.to_string(), "title": record.title, "kind": "file",
            })).collect::<Vec<_>>()), None),
            Err(error) => (None, Some(error.to_string())),
        },
        None => (Some(Vec::new()), None),
    };

    // Instance identity: the name is the instance's, not the brand.
    let subject_id = state
        .reads
        .as_ref()
        .and_then(|store| store.get_existing_agent_id().ok().flatten());
    let identity = state.reads.as_ref().and_then(|store| {
        let agent_id = subject_id?;
        store.latest_identity(agent_id).ok()?
    });

    let (control_reconciliations, control_reconciliations_error) = match (&state.reads, subject_id) {
        (Some(store), Some(agent_id)) => match store.pending_control_reconciliations(agent_id) {
            // The records hold whole grants, and a reader of this view only needs their number.
            Ok(facts) => (Some(facts.len()), None),
            Err(error) => (None, Some(error.to_string())),
        },
        _ => (None, None),
    };
    let persisted_step = match (&state.reads, subject_id) {
        (Some(store), Some(agent_id)) => store
            .cumulative_committed_step_no(agent_id)
            .ok()
            .filter(|n| *n > 0),
        _ => None,
    };
    let step = match (step, persisted_step) {
        (Some(live_step), Some(db_step)) => Some(live_step.max(db_step)),
        (Some(live_step), None) => Some(live_step),
        (None, Some(db_step)) => Some(db_step),
        (None, None) => None,
    };
    let recent_runtime_errors = match (&state.reads, subject_id) {
        (Some(store), Some(agent_id)) => store.recent_runtime_errors(agent_id, 5).unwrap_or_default(),
        _ => Vec::new(),
    };

    Json(json!({
        "control_reconciliations": control_reconciliations,
        "control_reconciliations_error": control_reconciliations_error,
        "status": status,
        "status_source": if blocked_reason.is_some() { "subject supervisor" } else { "recent outbox is not a thinking signal" },
        "blocked_reason": blocked_reason,
        "blocked_state": blocked_state,
        "recent_runtime_errors": recent_runtime_errors,
        "subject_id": subject_id.map(|id| id.to_string()),
        "outbox_wired": outbox_wired,
        "last_outbox_observed_at": last_outbox_observed_at,
        "identity": identity.map(|p| json!({
            "agent_id": p.agent_id.to_string(),
            "revision": p.revision,
            "display_name": p.display_name,
            "naming": p.naming,
            "soul": p.soul,
        })),
        "connected_clients": connected_clients,
        "step": step,
        "model": values.model,
        "auth_mode": values.auth_mode,
        "model_configured": values.model_configured,
        "inference_capacity": values.inference_capacity,
        "data_dir": values.data_dir,
        // Device discovery is not wired. The UI must not turn loopback HTTP
        // reachability into a fabricated green device presence signal.
        "devices": [],
        "device_discovery": "not_wired",
        "activities": [],
        "artifacts": artifacts,
        "artifacts_error": artifacts_error,
    }))
}

fn availability_json(availability: shenko_context_policy::Availability) -> Value {
    use shenko_context_policy::Availability::*;
    match availability {
        Available => json!({"state": "available"}),
        Degraded(reason) => json!({"state": "degraded", "reason": reason}),
        Unavailable(reason) => json!({"state": "unavailable", "reason": reason}),
    }
}

/// Window report from the committed record plus stored derivative identity;
/// `derivatives[].bytes` is the durable stored length, never payload bytes.
fn context_window_json(meta: &shenko_context_policy::CommittedWindowMeta) -> Value {
    let window = &meta.window;
    let kind = |entry: &shenko_context_policy::WindowEntry| match entry {
        shenko_context_policy::WindowEntry::Verbatim { .. } => "verbatim",
        shenko_context_policy::WindowEntry::Pointer { .. } => "pointer",
        shenko_context_policy::WindowEntry::Text { .. } => "text",
        shenko_context_policy::WindowEntry::Image { .. } => "image",
        shenko_context_policy::WindowEntry::Note { .. } => "note",
    };
    let mut counts = serde_json::Map::new();
    // The notebook is working state, not a payload: the report names the
    // revision and provenance the window carries and never the note text.
    let mut notes = Vec::new();
    for entry in &window.entries {
        let count = counts.entry(kind(entry).to_string()).or_insert(json!(0));
        *count = json!(count.as_u64().unwrap_or(0) + 1);
        if let shenko_context_policy::WindowEntry::Note { revision, source, .. } = entry {
            notes.push(json!({"revision": revision, "source": source}));
        }
    }
    json!({
        "id": window.id.to_string(),
        "generation": window.generation,
        "base": window.base,
        "policy_id": window.policy_id,
        "policy_version": window.policy_version,
        "model_generation": window.model_generation,
        "covers_through": window.covers_through,
        "entry_kinds": Value::Object(counts),
        "notes": notes,
        // With `call_states_delta` the map lists only the calls that changed
        // against the source window; without it, the complete baseline.
        "call_states": window.call_states,
        "call_states_delta": window.call_states_delta,
        "derivatives": meta
            .derivatives
            .iter()
            .map(|derivative| json!({
                "media_type": derivative.media_type,
                "blake3": derivative.blake3,
                "bytes": derivative.bytes,
            }))
            .collect::<Vec<_>>(),
        // Reported cost, including the conservative reusable-prefix bound;
        // never a backend KV cache-hit claim.
        "cost": window.cost,
    })
}

/// `GET /api/context` → the subject scope's committed window chain, installed
/// context-policy strategies and their availability against the observed
/// model capabilities. Every field is a real record: committed windows from
/// the durable chain, strategies/epochs/preference from the live registry.
/// `plugins_wired: false` means no live registry was supplied to this reporter
/// (as in deterministic no-model mode); it never fabricates an install.
/// `windows` is a bounded metadata page, newest generation first:
/// `?limit=` (default 50, clamped 1–200) bounds the page and `?before=<generation>`
/// pages strictly below that generation. `window_total` counts every committed
/// window under the scope; `has_older`/`next_before` carry the cursor while
/// older windows remain. Derivative payloads are never read or returned.
async fn lenses_handler(State(state): State<ApiState>) -> Json<Value> {
    Json(json!({"items": state.lenses.map(|lenses| lenses.list()).unwrap_or_default()}))
}

#[derive(Deserialize)]
struct LensQuery {
    #[serde(default)]
    locale: String,
}

/// One plugin's page as it is now. Its nodes are shown, never executed: a
/// node with an action is refused, because nothing here would admit it.
async fn lens_handler(State(state): State<ApiState>, axum::extract::Path(plugin): axum::extract::Path<String>, Query(query): Query<LensQuery>) -> (axum::http::StatusCode, Json<Value>) {
    let page = match state.lenses {
        Some(lenses) => lenses.open(&plugin, &query.locale).await.and_then(crate::presentation::plugin_page),
        None => Err("this host runs no plugins".to_owned()),
    };
    match page {
        Ok(nodes) => (axum::http::StatusCode::OK, Json(json!({"nodes": nodes}))),
        Err(error) => (axum::http::StatusCode::BAD_GATEWAY, Json(json!({"error": error}))),
    }
}

async fn context_handler(state: State<ApiState>, query: Query<ContextQuery>) -> Json<Value> {
    blocking(move || context_view(state, query)).await
}

fn context_view(
    State(state): State<ApiState>,
    Query(query): Query<ContextQuery>,
) -> Json<Value> {
    // The default page bound is the same live setting `/api/tasks` applies.
    let limit = query
        .limit
        .unwrap_or_else(|| crate::config_namespaces::page_limit(state.config.as_ref()))
        .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT) as u64;
    let max_output_tokens = state
        .config
        .as_ref()
        .and_then(|config| config.current_value("shenko.subject", "max_output_tokens"))
        .unwrap_or(Value::Null);
    let mut report = json!({
        "scope": Value::Null,
        "plugins_wired": false,
        "preference": [],
        "strategies": [],
        "capabilities": Value::Null,
        "availability": [],
        "windows": [],
        "max_output_tokens": max_output_tokens,
        "recent_steps": [],
        "runtime_errors": [],
    });
    if let Some(context) = &state.context {
        report["capabilities"] = context
            .capabilities
            .as_ref()
            .map(|caps| {
                json!({
                    "advertised": true,
                    "model": caps.binding.model(),
                    "max_context_tokens": caps.max_context_tokens,
                    "vision": caps.vision,
                })
            })
            .unwrap_or(Value::Null);
        if let Some(registry) = &context.registry {
            report["plugins_wired"] = json!(true);
            report["preference"] = json!(registry.preference());
            report["strategies"] = registry
                .installed()
                .iter()
                .map(|(manifest, epoch)| json!({
                    "id": manifest.id,
                    "version": manifest.version,
                    "contract": manifest.contract,
                    "requires": manifest.requires,
                    "epoch": epoch,
                }))
                .collect();
            let caps = u32::try_from(context.reserved_output_tokens).map(|reserved| {
                context.capabilities.as_ref()
                    .and_then(|caps| shenko_subject::input_model_caps(caps, reserved))
            });
            report["availability"] = match caps {
                Ok(Some(caps)) if caps.max_context > 0 => {
                    registry
                        .availability(&caps)
                        .into_iter()
                        .map(|(id, availability)| json!({
                            "id": id,
                            "availability": availability_json(availability),
                        }))
                        .collect()
                }
                Ok(None) => {
                    report["availability_note"] = json!(
                        "provider capabilities not observed; strategy availability not evaluated"
                    );
                    json!([])
                }
                Ok(Some(_)) => {
                    report["availability_note"] = json!(
                        "output reservation leaves no input context; strategy availability not evaluated"
                    );
                    json!([])
                }
                Err(_) => {
                    report["availability_note"] = json!(
                        "output reservation exceeds token budget type; strategy availability not evaluated"
                    );
                    json!([])
                }
            };
        }
    }
    let Some(store) = state.reads.as_ref() else {
        report["available"] = json!(false);
        report["note"] = json!("store 尚未接入 UI server");
        return Json(report);
    };
    let Some(agent_id) = (match store.get_existing_agent_id() {
        Ok(agent_id) => agent_id,
        Err(error) => {
            report["available"] = json!(false);
            report["note"] = json!(format!("subject identity unreadable: {error}"));
            return Json(report);
        }
    }) else {
        report["available"] = json!(false);
        report["note"] = json!("subject 尚未初始化");
        return Json(report);
    };
    let (head, _) = match store.load_subject(agent_id) {
        Ok(subject) => subject,
        Err(error) => {
            report["available"] = json!(false);
            report["scope"] = json!({"agent_id": agent_id.to_string()});
            report["note"] = json!(format!("subject head unreadable: {error}"));
            return Json(report);
        }
    };
    let scope_id = shenko_types::ids::EntityId(head.branch_id.0);
    report["scope"] = json!({
        "agent_id": agent_id.to_string(),
        "branch_id": scope_id.to_string(),
    });
    let log = shenko_context_policy::StoreWindowLog::new(Arc::clone(store), scope_id);
    let scope_facts = (|| -> Result<Value, String> {
        // Bounded metadata page: bodies stay text, derivative payloads are
        // never materialized or hashed; `bytes` is the recorded length.
        let page = log.meta_page(query.before, limit).map_err(|e| e.to_string())?;
        let next_before = page
            .windows
            .last()
            .filter(|_| page.has_older)
            .map(|meta| meta.window.generation);
        let recent_steps: Vec<_> = store
            .list_step_inspects(agent_id, (limit as usize).min(50))
            .unwrap_or_default()
            .into_iter()
            .map(project_step_inspect)
            .collect();
        let runtime_errors = store
            .recent_runtime_errors(agent_id, 20)
            .unwrap_or_default();
        Ok(json!({
            "model_generation": store.context_model_generation(scope_id).map_err(|e| e.to_string())?,
            "profile_digest": store.context_profile(scope_id).map_err(|e| e.to_string())?.map(|(_, digest)| digest),
            "window_total": page.total,
            "has_older": page.has_older,
            "next_before": next_before,
            "windows": page
                .windows
                .iter()
                .map(context_window_json)
                .collect::<Vec<_>>(),
            "recent_steps": recent_steps,
            "runtime_errors": runtime_errors,
        }))
    })();
    match scope_facts {
        Ok(facts) => {
            if let (Some(report), Some(facts)) = (report.as_object_mut(), facts.as_object()) {
                report.extend(facts.iter().map(|(k, v)| (k.clone(), v.clone())));
            }
            report["available"] = json!(true);
        }
        Err(error) => {
            report["available"] = json!(false);
            report["note"] = json!(format!("context window chain unreadable: {error}"));
        }
    }
    Json(report)
}

#[cfg(test)]
mod context_tests {
    use super::*;

    #[tokio::test]
    async fn unwired_context_does_not_invent_plugins_or_windows() {
        let Json(report) = context_handler(
            State(ApiState::new()),
            Query(ContextQuery { limit: None, before: None }),
        ).await;
        assert_eq!(report["available"], false);
        assert_eq!(report["plugins_wired"], false);
        assert_eq!(report["strategies"], json!([]));
        assert_eq!(report["windows"], json!([]));
        assert_eq!(report["capabilities"], Value::Null);
    }

    #[test]
    fn window_report_retains_policy_cost_and_derivative_identity_not_payload() {
        use shenko_context_policy::{
            CommittedWindow, CommittedWindowMeta, Derivative, DerivativeMeta, WindowEntry,
        };
        let mut window = CommittedWindow::genesis();
        window.policy_id = Some("snapcompact".into());
        window.policy_version = Some("test-decoder".into());
        window.entries.push(WindowEntry::Image { from: 1, to: 9, derivative: 0, tokens: 7 });
        window.entries.push(WindowEntry::Note {
            revision: 3,
            source: shenko_context_policy::NoteSource::Tool,
            text: "working state".into(),
            tokens: 4,
        });
        // The stored frame's real identity; the report must show it without
        // the payload ever reaching the reader.
        let stored = Derivative::new("image/png", vec![1, 2, 3]);
        window.cost.window_tokens = 7;
        window.cost.reusable_prefix_tokens = 0;
        window.cost.recompute_tokens = 7;
        let meta = CommittedWindowMeta {
            window,
            derivatives: vec![DerivativeMeta {
                media_type: stored.media_type.clone(),
                blake3: stored.blake3.clone(),
                bytes: stored.bytes.len() as u64,
            }],
        };
        let window = &meta.window;
        let report = context_window_json(&meta);
        assert_eq!(report["id"], window.id.to_string());
        assert_eq!(report["policy_id"], "snapcompact");
        assert_eq!(report["policy_version"], "test-decoder");
        assert_eq!(report["entry_kinds"]["image"], 1);
        assert_eq!(report["entry_kinds"]["note"], 1);
        // Revision and provenance are reported; the authored text is not a
        // payload the report hands out.
        assert_eq!(report["notes"], json!([{"revision": 3, "source": "tool"}]));
        assert!(!report.to_string().contains("working state"));
        assert_eq!(report["cost"], json!(window.cost));
        assert_eq!(report["call_states_delta"], false, "a genesis body carries its complete baseline");
        assert_eq!(report["derivatives"][0]["bytes"], 3);
        assert_eq!(report["derivatives"][0]["blake3"], meta.derivatives[0].blake3);
        assert!(report["derivatives"][0].get("payload").is_none());
    }
}

// ---------------------------------------------------------------------------
// Attachments: bytes the owner attaches to a browser submission.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct UploadQuery {
    name: String,
}

/// `POST /api/attachments?name=<file name>` with the raw bytes as the body and
/// the browser's `Content-Type`. The bytes are sealed into the CAS first; the
/// answer is the reference a later submission may carry. Uploading alone
/// tells the subject nothing: only an admitted submission does.
async fn upload_attachment_handler(
    State(state): State<ApiState>,
    Query(query): Query<UploadQuery>,
    headers: axum::http::HeaderMap,
    body: bytes::Bytes,
) -> (axum::http::StatusCode, Json<Value>) {
    use axum::http::StatusCode;
    let Some(store) = state.store.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "accepted": false, "error": "ATTACHMENT_UNAVAILABLE: no store is attached" })));
    };
    let media_type = shenko_store::web_attachment::normalise_media_type(
        headers.get(axum::http::header::CONTENT_TYPE).and_then(|value| value.to_str().ok()),
    );
    let store = store.clone();
    let sealed = tokio::task::spawn_blocking(move || store.seal_web_attachment(&body, &query.name, &media_type)).await;
    match sealed {
        Ok(Ok(attachment)) => (StatusCode::OK, Json(json!({ "accepted": true, "attachment": attachment }))),
        Ok(Err(error)) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "accepted": false, "error": error.to_string() }))),
        Err(error) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "accepted": false, "error": error.to_string() }))),
    }
}

#[derive(Deserialize)]
struct AttachmentQuery {
    #[serde(rename = "type")]
    media_type: Option<String>,
}

/// `GET /api/attachments/{digest}?type=<media type>`: the stored bytes. Only
/// raster images are served inline under their own type, for thumbnails;
/// everything else is a download, so stored bytes are never rendered as a
/// same-origin page.
async fn attachment_bytes_handler(
    State(state): State<ApiState>,
    AxumPath(digest): AxumPath<String>,
    Query(query): Query<AttachmentQuery>,
) -> axum::response::Response {
    use axum::http::{StatusCode, header};
    use axum::response::IntoResponse;
    let Some(store) = state.reads.as_ref() else {
        return (StatusCode::SERVICE_UNAVAILABLE, "no store").into_response();
    };
    let digest = shenko_types::object::Digest(digest);
    let store = store.clone();
    let read = tokio::task::spawn_blocking({
        let digest = digest.clone();
        move || store.web_attachment_bytes(&digest)
    })
    .await;
    let Ok(Ok(bytes)) = read else {
        return (StatusCode::NOT_FOUND, "attachment not found").into_response();
    };
    let declared = shenko_store::web_attachment::normalise_media_type(query.media_type.as_deref());
    let inline = matches!(declared.as_str(), "image/png" | "image/jpeg" | "image/gif" | "image/webp" | "image/avif");
    let content_type = if inline { declared } else { "application/octet-stream".to_owned() };
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
            (header::CONTENT_SECURITY_POLICY, "sandbox; default-src 'none'".to_owned()),
            (header::CACHE_CONTROL, "private, max-age=31536000, immutable".to_owned()),
            (header::CONTENT_DISPOSITION, if inline { "inline".to_owned() } else { "attachment".to_owned() }),
        ],
        bytes,
    )
        .into_response()
}

// ---------------------------------------------------------------------------
// Files: the Finder-like view of every file system the subject reaches.
// ---------------------------------------------------------------------------

/// `GET /api/files/roots`: the home, other declared mounts and other nodes.
async fn file_roots_handler(State(state): State<ApiState>) -> Json<Value> {
    let Some(mounts) = state.file_mounts.clone() else {
        return Json(json!({ "available": false, "roots": [], "nodes_known": state.file_peers.is_some(),
            "error": "运行时未提供已准入的文件系统" }));
    };
    let peers = state.file_peers.clone().unwrap_or_default();
    match tokio::task::spawn_blocking(move || crate::files::roots(&mounts, &peers)).await {
        Ok(roots) => Json(json!({ "available": true, "roots": roots, "nodes_known": state.file_peers.is_some() })),
        Err(error) => Json(json!({ "available": false, "roots": [], "nodes_known": state.file_peers.is_some(), "error": error.to_string() })),
    }
}

#[derive(Deserialize)]
struct FileListQuery {
    root: String,
    #[serde(default)]
    path: String,
}

/// `GET /api/files/list?root=<id>&path=<native tokens>`: bounded metadata.
/// Like configuration discover/read, metadata uses the existing read-only API
/// convention; it does not grant administrative effects or file-content reads.
async fn file_list_handler(State(state): State<ApiState>, Query(query): Query<FileListQuery>) -> Json<Value> {
    let Some(mounts) = state.file_mounts.clone() else {
        return Json(json!({ "available": false, "entries": [], "truncated": false,
            "error": "运行时未提供已准入的文件系统" }));
    };
    let listed = tokio::task::spawn_blocking(move || crate::files::list(&mounts, &query.root, &query.path)).await;
    match listed {
        Ok(Ok(listing)) => Json(json!({ "available": true, "entries": listing.entries, "truncated": listing.truncated })),
        Ok(Err(error)) => Json(json!({ "available": true, "entries": [], "truncated": false, "error": error })),
        Err(error) => Json(json!({ "available": false, "entries": [], "truncated": false, "error": error.to_string() })),
    }
}

#[cfg(test)]
mod file_boundary_tests {
    use super::*;

    #[tokio::test]
    async fn files_without_runtime_authority_are_unavailable_even_with_a_data_directory() {
        let state = ApiState::new().with_data_dir("an-unvalidated-installation");
        let Json(roots) = file_roots_handler(State(state.clone())).await;
        assert_eq!(roots["available"], false);
        assert!(roots["error"].is_string());
        let Json(listing) = file_list_handler(State(state), Query(FileListQuery {
            root: "mount:/home".to_owned(), path: String::new(),
        })).await;
        assert_eq!(listing["available"], false);
        assert!(listing["error"].is_string());
        assert_eq!(listing["truncated"], false);
    }

    fn init_test_subject(store: &Store) -> anyhow::Result<shenko_types::ids::EntityId> {
        use shenko_types::{
            commit::CommitRef,
            ids::{BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration},
            subject::{GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState},
            task::TaskRecord,
        };
        let agent = EntityId::new();
        let branch = BranchId(EntityId::new().0);
        let first = EntityId::new();
        let root_task_id = EntityId::new();
        let zero = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
        let seed_ref = store.cas.seal_object(b"{}", "application/json", "test", "seed", 1)?.object;
        let genesis = SubjectGenesis {
            genesis_id: EntityId::new(),
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: seed_ref.clone(),
            initial_profile_ref: seed_ref.clone(),
            home_manifest_ref: seed_ref.clone(),
            bootstrap_event_ref: seed_ref,
            created_commit: zero,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: branch.clone(),
            subject_root_task_id: root_task_id,
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id: store.ledger.ledger_id(), genesis_id: genesis.genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: zero,
            next_step_id: first,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let step = SubjectStep {
            step_id: first,
            branch_id: branch,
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
        let root_task = TaskRecord::subject_root(root_task_id, agent, genesis.seed_manifest_ref.clone(), zero);
        store.initialize_genesis(&genesis, &head, &step, &root_task)?;
        Ok(agent)
    }

    #[tokio::test]
    async fn tasks_endpoint_keeps_delegations_older_than_the_page_bound() -> anyhow::Result<()> {
        use anyhow::Context as _;
        use shenko_types::{
            commit::CommitRef,
            ids::{EntityId, LedgerSeq},
            store::WriteBatch,
            task::{TaskOwner, TaskRecord},
        };
        let dir = std::env::temp_dir().join(format!("shenko-task-page-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("head.db"), dir.join("cas"))?);
        let agent = init_test_subject(&store)?;
        let (head, step) = store.load_subject(agent)?;
        let input = store.cas.seal_object(b"{}", "application/json", "test", "input", 1)?.object;
        let zero = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
        let delegation_id = EntityId::new();
        let mut batch = WriteBatch::new();
        let mut delegation = TaskRecord::subject_root(delegation_id, agent, input.clone(), zero);
        delegation.kind = "model.child".into();
        delegation.owner = TaskOwner::Task { id: head.subject_root_task_id };
        delegation.created_by_step_id = Some(step.step_id);
        delegation.memos.insert("intent_id".into(), json!(delegation_id));
        batch.task_upserts.push(delegation);
        let mut fillers = Vec::new();
        for _ in 0..60u32 {
            let id = EntityId::new();
            let mut task = TaskRecord::subject_root(id, agent, input.clone(), zero);
            task.kind = "fixture.task".into();
            task.created_by_step_id = Some(step.step_id);
            batch.task_upserts.push(task);
            fillers.push(id);
        }
        store.commit(batch)?;
        {
            let conn = rusqlite::Connection::open(dir.join("head.db"))?;
            conn.execute("UPDATE tasks SET created_at=?2 WHERE task_id=?1",
                rusqlite::params![head.subject_root_task_id.to_string(), "2026-12-24 00:00:00"])?;
            conn.execute("UPDATE tasks SET created_at=?2 WHERE task_id=?1",
                rusqlite::params![delegation_id.to_string(), "2026-12-24 00:00:01"])?;
            for (index, id) in fillers.iter().enumerate() {
                conn.execute("UPDATE tasks SET created_at=?2 WHERE task_id=?1",
                    rusqlite::params![id.to_string(), format!("2026-12-24 00:01:{index:02}")])?;
            }
            conn.execute(
                "INSERT INTO subject_intents
                    (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq)
                 VALUES(?1,?2,?3,'delegation','fixture','{}','\"decision\"','claimed',0,0)",
                rusqlite::params![delegation_id.to_string(), step.step_id.to_string(), agent.to_string()],
            )?;
        }
        let state = ApiState::new().with_store(Arc::clone(&store));
        let Json(page) = tasks_handler(State(state), Query(TasksQuery { limit: None })).await;
        assert_eq!(page["available"], true);
        assert_eq!(page["subject_id"], agent.to_string());
        assert_eq!(page["delegations_complete"], true);
        let items = page["items"].as_array().context("items array")?;
        assert_eq!(items.len(), 52, "保留最近 50 项，补回更早的委派和父节点");
        let branch = items.iter().find(|task| task["task_id"] == delegation_id.to_string())
            .context("older delegation branch must survive the page bound")?;
        assert_eq!(branch["role"], "delegation");
        assert_eq!(branch["created_by_step_id"], step.step_id.to_string());
        assert_eq!(branch["parent_task_id"], head.subject_root_task_id.to_string());
        assert!(items.iter().any(|task| task["task_id"] == branch["parent_task_id"] && task["role"] == "subject_root"));
        assert!(!items.iter().any(|task| task["task_id"] == fillers[0].to_string()), "无关的旧任务仍留在页外");
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn an_unchanged_conversation_view_answers_304_until_a_message_arrives() -> anyhow::Result<()> {
        use axum::{body::Body, http::{Request, StatusCode, header}};
        use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};
        use tower::ServiceExt as _;
        let dir = std::env::temp_dir().join(format!("shenko-conversation-tag-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("head.db"), dir.join("cas"))?);
        let agent = init_test_subject(&store)?;
        let app = router(ApiState::new().with_store(Arc::clone(&store)));
        let read = async |tag: &str| -> anyhow::Result<(StatusCode, String, Vec<u8>)> {
            let reply = app.clone().oneshot(Request::builder().uri("/api/conversations")
                .header(header::IF_NONE_MATCH, tag).body(Body::empty())?).await?;
            let status = reply.status();
            let tag = reply.headers()[header::ETAG].to_str()?.to_owned();
            Ok((status, tag, axum::body::to_bytes(reply.into_body(), usize::MAX).await?.to_vec()))
        };
        let (status, tag, _) = read("\"other\"").await?;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(read(&tag).await?, (StatusCode::NOT_MODIFIED, tag.clone(), Vec::new()));

        let at = chrono::Utc::now();
        store.retain_inbox_event(agent, &InboxEvent {
            event_id: EntityId::new(), kind: InboxEventKind::Message, created_at: at, source: "channel/qq".into(),
            payload: json!({
                "schema_version": 1, "provider": "qq", "account": "qq:1", "transport_identity_domain": "test:qq",
                "conversation": "group:2", "message_id": "3", "received_at": at, "occurred_at": at,
                "actor": {"platform_id": "member"}, "content": {"text": "来信"},
                "reply_target": {"kind": "group", "id": "2", "label": "群聊", "account": "qq:1"}
            }),
        })?;
        let (status, moved, body) = read(&tag).await?;
        assert_eq!(status, StatusCode::OK);
        assert_ne!(moved, tag);
        assert_eq!(serde_json::from_slice::<Value>(&body)?["messages"][0]["text"], "来信");

        // An imported publication keeps a far higher sequence of its source.
        // A local change below it still moves the tag.
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        for (id, seq) in [("imported", 1_000_000), ("local", 1)] {
            conn.execute("INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq)
                VALUES(?1,'step',?2,'reply','fixture','{}','decision','claimed',?3,?3)",
                rusqlite::params![id, agent.to_string(), seq])?;
        }
        let (_, before, _) = read(&moved).await?;
        conn.execute("UPDATE subject_intents SET state='unknown',updated_seq=2 WHERE intent_id='local'", [])?;
        assert_eq!(read(&before).await?.0, StatusCode::OK);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn memory_endpoint_returns_real_persisted_entries_intents_and_filters() -> anyhow::Result<()> {
        use anyhow::{Context as _, ensure};
        use crate::config_service::{
            MemoryBackingLink, MemoryProviderDescriptor, MemoryViewEntryCounts, MemoryViewFacet,
            MemoryViewItem, MemoryViewResult,
        };

        struct TestMemoryPlugin(Arc<Store>);
        impl MemoryViewProvider for TestMemoryPlugin {
            fn descriptor(&self) -> MemoryProviderDescriptor {
                MemoryProviderDescriptor {
                    id: "test.plugin.memory".into(),
                    title: "Test Pluggable Memory".into(),
                    capabilities: vec!["search".into(), "backing_link".into()],
                }
            }
            fn query(
                &self,
                agent_id: shenko_types::ids::EntityId,
                query: &MemoryViewQuery,
            ) -> anyhow::Result<MemoryViewResult> {
                let filter = shenko_store::memory::MemoryQueryFilter {
                    agent_id: Some(agent_id),
                    knowledge_kinds: &query.kinds,
                    scopes: &query.scopes,
                    include_retired: query.include_retired,
                };
                let rows = self.0.query_memory(query.text.as_deref(), &filter, query.limit)?;
                let counts = self.0.memory_summary_counts(agent_id)?;
                let items = rows
                    .into_iter()
                    .map(|e| MemoryViewItem {
                        id: e.entry_id.to_string(),
                        kind: e.kind,
                        scope: e.scope,
                        content: e.content,
                        status: if e.deleted { "forgotten" } else if e.superseded_by.is_some() { "superseded" } else { "current" }.into(),
                        confidence: e.confidence,
                        applicability: e.applicability,
                        source: e.source,
                        source_ref: e.source_ref,
                        record_revision: e.record_revision,
                        created_at_ms: e.created_at_ms,
                        superseded_by: e.superseded_by.map(|id| id.to_string()),
                        supersedes: e.supersedes.map(|id| id.to_string()),
                        facets: vec![MemoryViewFacet { label: "Backend".into(), value: "custom".into() }],
                        backing_link: Some(MemoryBackingLink {
                            kind: "opaque".into(),
                            label: "Custom Ref".into(),
                            mount_id: None,
                            relative_path: None,
                            ref_id: Some("custom:1".into()),
                        }),
                    })
                    .collect();
                Ok(MemoryViewResult {
                    items,
                    counts: MemoryViewEntryCounts {
                        live_entries: counts.live_entries,
                        retired_entries: counts.retired_entries,
                    },
                })
            }
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!("shenko-api-mem-{}", shenko_types::ids::EntityId::new()));
            std::fs::create_dir_all(&dir)?;
            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let agent = init_test_subject(&store)?;

            let committed_id = shenko_types::ids::EntityId::new();
            let accepted_id = shenko_types::ids::EntityId::new();
            let content_obj = store.cas.seal_object("用户喜欢深色主题".as_bytes(), "text/plain", "memory", "text", 1)?.object;
            let req1 = shenko_store::memory::MemoryIntentRequest {
                intent_id: committed_id,
                agent_id: agent,
                operation: shenko_store::memory::MEMORY_OP_SAVE.into(),
                knowledge_kind: "preference".into(),
                scope: "personal".into(),
                content: "用户喜欢深色主题".into(),
                content_ref: Some(content_obj),
                entry_id: Some(committed_id),
                supersedes_entry_id: None,
                applicability: Some("WebUI".into()),
                confidence: Some(0.9),
                base_revision: None,
                idempotency_key: Some("pref-dark".into()),
                sources: vec!["session/1".into()],
            };
            let rec1 = shenko_store::memory::MemoryIntentRecord::from_request(&req1);
            store.admit_memory_intent(&rec1, req1.content_ref.as_ref())?;
            let mut entry = shenko_store::memory::MemoryEntry::new(agent, "用户喜欢深色主题");
            entry.entry_id = committed_id;
            entry.kind = "preference".into();
            entry.scope = "personal".into();
            entry.applicability = Some("WebUI".into());
            entry.confidence = Some(0.9);
            store.commit_memory_intent(&entry, committed_id)?;

            let pending_obj = store.cas.seal_object("待落盘的提醒".as_bytes(), "text/plain", "memory", "text", 1)?.object;
            let req2 = shenko_store::memory::MemoryIntentRequest {
                intent_id: accepted_id,
                agent_id: agent,
                operation: shenko_store::memory::MEMORY_OP_SAVE.into(),
                knowledge_kind: "note".into(),
                scope: "work".into(),
                content: "待落盘的提醒".into(),
                content_ref: Some(pending_obj),
                entry_id: Some(accepted_id),
                supersedes_entry_id: None,
                applicability: None,
                confidence: None,
                base_revision: None,
                idempotency_key: Some("pending-1".into()),
                sources: vec![],
            };
            let rec2 = shenko_store::memory::MemoryIntentRecord::from_request(&req2);
            store.admit_memory_intent(&rec2, req2.content_ref.as_ref())?;

            // 1. Without any registered memory plugin -> honest provider: null, core intents still visible.
            let bare = ApiState::new().with_store(Arc::clone(&store));
            let Json(no_plugin) = memory_handler(State(bare), Query(MemoryQuery::default())).await;
            ensure!(no_plugin["available"] == true);
            ensure!(no_plugin["provider"].is_null());
            ensure!(no_plugin["note"] == "未安装记忆插件");
            ensure!(no_plugin["items"].as_array().context("items array")?.is_empty());
            ensure!(no_plugin["intents"].as_array().context("intents array")?.len() == 2);

            // 2. With a pluggable MemoryViewProvider registered -> plugin items, facets, backing_link & filters.
            let state = ApiState::new()
                .with_store(Arc::clone(&store))
                .with_memory_view(Arc::new(TestMemoryPlugin(Arc::clone(&store))));
            let Json(all) = memory_handler(State(state.clone()), Query(MemoryQuery::default())).await;
            ensure!(all["available"] == true && all["note"].is_null());
            ensure!(all["provider"]["id"] == "test.plugin.memory");
            ensure!(all["items"].as_array().context("all items")?.len() == 1);
            ensure!(all["items"][0]["status"] == "current");
            ensure!(all["items"][0]["kind"] == "preference");
            ensure!(all["items"][0]["backing_link"]["kind"] == "opaque");
            ensure!(all["intents"].as_array().context("all intents")?.len() == 2);
            ensure!(all["counts"]["live_entries"] == 1);
            ensure!(all["counts"]["intents_committed"] == 1);
            ensure!(all["counts"]["intents_accepted"] == 1);

            let Json(filtered) = memory_handler(State(state), Query(MemoryQuery {
                q: Some("深色".into()),
                state: Some("accepted".into()),
                ..MemoryQuery::default()
            })).await;
            ensure!(filtered["items"].as_array().context("filtered items")?.len() == 1);
            ensure!(filtered["intents"].as_array().context("filtered intents")?.len() == 1);
            ensure!(filtered["intents"][0]["state"] == "accepted");

            drop(store);
            std::fs::remove_dir_all(dir)?;
            Ok(())
        })
    }

    #[test]
    fn config_and_steps_endpoints_expose_plugin_schemas_and_step_projection() -> anyhow::Result<()> {
        use anyhow::{Context as _, ensure};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!("shenko-api-cfg-{}", shenko_types::ids::EntityId::new()));
            std::fs::create_dir_all(&dir)?;
            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let _agent = init_test_subject(&store)?;

            let config = Arc::new(ConfigService::new(Arc::clone(&store)));
            let state = ApiState::new()
                .with_store(Arc::clone(&store))
                .with_config(Arc::clone(&config))
                .with_inference(InferenceStatus::new(Some("swift-qwen3.8-27b-nvfp4".into()), true));

            let Json(cfg) = config_handler(State(state.clone())).await;
            ensure!(cfg["available"] == true);
            ensure!(cfg["model"] == "swift-qwen3.8-27b-nvfp4");
            let ns = cfg["namespaces"].as_array().context("namespaces array")?;
            ensure!(ns.iter().any(|n| {
                n["namespace"] == "shenko.ui"
                    && n["category"] == "interface"
                    && n["keys"].as_array().is_some_and(|keys| !keys.is_empty())
            }));
            let entries = cfg["entries"].as_array().context("entries array")?;
            let ui_entry = entries
                .iter()
                .find(|e| e["namespace"] == "shenko.ui" && e["logical_key"] == "page_limit")
                .context("shenko.ui/page_limit entry")?;
            ensure!(ui_entry["schema"]["control"] == "number");
            ensure!(ui_entry["effective_value"] == 50);
            ensure!(ui_entry["adoption_status"] == "default");

            let Json(steps) = steps_handler(State(state), Query(StepsQuery::default())).await;
            ensure!(steps["available"] == true);
            ensure!(steps["cumulative_step_no"] == 0);
            ensure!(steps["items"].as_array().context("steps items")?.len() == 1);

            drop(config);
            drop(store);
            std::fs::remove_dir_all(dir)?;
            Ok(())
        })
    }

    #[test]
    fn subject_reconcile_endpoint_requires_owner_unblocks_dispatch_lost_and_rejects_non_debt()
    -> anyhow::Result<()> {
        use anyhow::{Context as _, ensure};
        use axum::http::{HeaderMap, HeaderValue, StatusCode};
        use shenko_types::{
            ids::EntityId,
            subject::{InferenceRetryFact, SubjectRetryEvidence, SubjectStepState},
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "shenko-api-reconcile-{}",
                EntityId::new()
            ));
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(&dir)?;

            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let agent = init_test_subject(&store)?;
            let installation_id = store.ledger.ledger_id();
            let delivery_path = crate::owner::prepare_owner_claim(&store, &dir, installation_id)?
                .context("expected claim delivery file")?;
            let delivery: Value = serde_json::from_slice(&std::fs::read(&delivery_path)?)?;
            let cap = delivery["capability"].as_str().context("claim capability")?;
            let claimed = crate::owner::claim_installation(&store, &dir, installation_id, cap)?;
            let bearer = claimed.admin_bearer.context("owner admin bearer")?;

            let state = ApiState::new()
                .with_store(Arc::clone(&store))
                .with_owner(OwnerState {
                    store: Arc::clone(&store),
                    installation_id,
                    data_dir: dir.clone(),
                });

            // 1. Unauthenticated caller is refused (403).
            let (status, Json(unauth)) = subject_reconcile_handler(
                State(state.clone()),
                HeaderMap::new(),
                axum::body::Bytes::new(),
            )
            .await;
            ensure!(status == StatusCode::FORBIDDEN && unauth["code"] == "OWNER_REQUIRED");

            let mut owner_headers = HeaderMap::new();
            owner_headers.insert("x-shenko-admin", HeaderValue::from_str(&bearer)?);

            // 2. Authenticated owner on non-DispatchLost Planned step gets 409 Conflict.
            let (status, Json(conflict)) = subject_reconcile_handler(
                State(state.clone()),
                owner_headers.clone(),
                axum::body::Bytes::new(),
            )
            .await;
            ensure!(status == StatusCode::CONFLICT && conflict["ok"] == false);

            // 3. Stage a real RetryPending(DispatchLost) step and reconcile via POST handler.
            let (_head, mut step) = store.load_subject(agent)?;
            let original_req = EntityId::new();
            let plan_ref = store
                .cas
                .seal_object(b"{}", "application/json", "input_plans", "subject_step_input", 15)?
                .object;
            let dl_bytes = serde_json::to_vec(&SubjectRetryEvidence {
                request_id: original_req,
                fact: InferenceRetryFact::DispatchLost {
                    reason: "simulated transport timeout".into(),
                },
            })?;
            let dl_ref = store
                .cas
                .seal_object(&dl_bytes, "application/json", "retry_evidence", "subject_retry_evidence", 1)?
                .object;
            step.state = SubjectStepState::RetryPending;
            step.input_plan_ref = Some(plan_ref);
            step.context_revision = Some(step.step_no);
            step.active_request_id = Some(original_req);
            step.retry_reason_ref = Some(dl_ref);
            {
                let conn = rusqlite::Connection::open(dir.join("shenko.db"))?;
                conn.execute(
                    "UPDATE subject_steps SET state = 'retry_pending', data = ?1 WHERE step_id = ?2",
                    rusqlite::params![serde_json::to_string(&step)?, step.step_id.to_string()],
                )?;
            }

            let (status, Json(ok_body)) = subject_reconcile_handler(
                State(state.clone()),
                owner_headers.clone(),
                axum::body::Bytes::from_static(br#"{"reason":"operator verified vLLM stopped"}"#),
            )
            .await;
            ensure!(
                status == StatusCode::OK
                    && ok_body["ok"] == true
                    && ok_body["step_no"] == 1
                    && ok_body["state"] == "retry_pending"
                    && ok_body["original_request_id"] == original_req.to_string(),
                "unexpected reconcile response: {status} {ok_body}"
            );

            let (_, updated) = store.load_subject(agent)?;
            let evidence: SubjectRetryEvidence = serde_json::from_slice(
                &store
                    .cas
                    .read_object(&updated.retry_reason_ref.context("reconciled evidence")?.digest)?,
            )?;
            ensure!(
                evidence.request_id == original_req
                    && matches!(
                        evidence.fact,
                        InferenceRetryFact::OperatorReconciled { ref reason }
                            if reason == "operator verified vLLM stopped"
                    )
            );

            // 4. Re-calling once already reconciled returns 409 Conflict.
            let (status, Json(again)) = subject_reconcile_handler(
                State(state),
                owner_headers,
                axum::body::Bytes::new(),
            )
            .await;
            ensure!(status == StatusCode::CONFLICT && again["ok"] == false);

            drop(store);
            std::fs::remove_dir_all(dir)?;
            Ok(())
        })
    }

    #[test]
    fn steps_endpoint_reads_patchwork_sources_without_guessing_from_prompt_text() -> anyhow::Result<()> {
        use anyhow::{Context as _, ensure};
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "shenko-api-provenance-{}",
                shenko_types::ids::EntityId::new()
            ));
            std::fs::create_dir_all(&dir)?;
            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let agent = init_test_subject(&store)?;
            let (_head, mut step) = store.load_subject(agent)?;
            let channel_event_id = shenko_types::ids::EntityId::new();
            let staged_model_text = format!(
                "[平台发送时间 2026-12-30T08:00:00Z] [event {channel_event_id}] [发言者 Alice（群名片 阿丽） · QQ 群「户外徒步群」回复目标 audience=qqo-group id=G1] 周末聚餐吗？"
            );
            let frozen_s0 = json!({
                "schema_version": 18,
                "step_id": step.step_id,
                "step_no": 1,
                "events": [{
                    "event_id": channel_event_id,
                    "kind": "message",
                    "source": "qq-official",
                    "created_at": "2026-12-30T08:00:00Z",
                    "payload": {
                        "schema_version": 1,
                        "provider": "qq-official",
                        "account": "qq:app-1",
                        "transport_identity_domain": "qq-official",
                        "message_id": "msg-1",
                        "occurred_at": "2026-12-30T08:00:00Z",
                        "received_at": "2026-12-30T08:00:00Z",
                        "actor": {"platform_id": "U1", "display_name": "Alice", "alias": "阿丽"},
                        "content": {"text": "周末聚餐吗？"},
                        "reply_target": {"kind": "group", "id": "G1", "label": "群「户外徒步群」", "account": "qq:app-1"}
                    }
                }],
                "identity_provider_revision": "shenko.identity/default@1",
                "identity": null,
                "payload": {
                    "system_prompt": "Core 主体自修改认知单元",
                    "messages": [
                        { "role": "user", "parts": [{ "type": "text", "text": "没有新的外部输入，继续观察" }] },
                        { "role": "user", "parts": [{ "type": "text", "text": &staged_model_text }] }
                    ],
                    "tools": []
                },
                "context": {"payload_layout": {"history_message_count": 0, "idle_message_count": 1,
                    "system_sections": [
                        {"label":"Frame","source":"frame@2","end_byte":5},
                        {"label":"Persona","source":"identity@1","end_byte":"Core 主体自修改认知单元".len()}
                    ]}},
                "contributions": [{
                    "producer": "pma.memory-intervention",
                    "author": "subject",
                    "reason": "在 S0 前注入高相关历史记忆提醒",
                    "text": "请留意先前的偏好约定"
                }]
            });
            let plan_ref = store
                .cas
                .seal_object(
                    &serde_json::to_vec(&frozen_s0)?,
                    "application/json",
                    "input_plans",
                    "subject_step_input",
                    15,
                )?
                .object;
            step.input_plan_ref = Some(plan_ref);
            {
                let conn = rusqlite::Connection::open(dir.join("shenko.db"))?;
                conn.execute(
                    "UPDATE subject_steps SET data = ?1 WHERE step_id = ?2",
                    rusqlite::params![serde_json::to_string(&step)?, step.step_id.to_string()],
                )?;
            }

            let state = ApiState::new().with_store(Arc::clone(&store));
            let Json(steps) = steps_handler(State(state), Query(StepsQuery::default())).await;
            ensure!(steps["available"] == true);
            let prompts = steps["items"][0]["system_prompts"]
                .as_array()
                .context("system_prompts array")?;
            let rows: Vec<_> = prompts.iter().filter(|p| p["kind"] == "system_prompt").collect();
            ensure!(rows.len() == 2 && rows[0]["inserted_by"] == "frame@2" && rows[1]["inserted_by"] == "identity@1");
            ensure!(rows[0]["text"] == "Core " && rows[1]["text"] == "主体自修改认知单元");
            let ctx = prompts.iter().find(|p| p["kind"] == "step_context").context("runtime context")?;
            ensure!(ctx["inserted_by"] == "shenko-subject · idle_perception");
            let contrib = prompts.iter().find(|p| p["kind"] == "contribution").context("contribution")?;
            ensure!(contrib["inserted_by"] == "pma.memory-intervention" && contrib["reason"] == "在 S0 前注入高相关历史记忆提醒");
            ensure!(prompts.iter().all(|p| p.get("self_modified").is_none() && p.get("kv_cache_note").is_none()));
            let inputs = steps["items"][0]["inputs"].as_array().context("inputs array")?;
            ensure!(inputs.len() == 1, "one selected input expected: {inputs:?}");
            ensure!(inputs[0]["preview"] == "周末聚餐吗？");
            ensure!(inputs[0]["model_text"] == staged_model_text.as_str());
            ensure!(inputs[0]["actor"]["display_name"] == "Alice");
            ensure!(inputs[0]["actor"]["group_alias"] == "阿丽");
            ensure!(inputs[0]["actor"]["group_name"] == "户外徒步群");
            ensure!(inputs[0]["actor"]["platform_id"] == "U1");

            drop(store);
            std::fs::remove_dir_all(dir)?;
            Ok(())
        })
    }

    #[test]
    fn steps_endpoint_reports_reasoning_status_source_and_bounded_page_summary() -> anyhow::Result<()> {
        use anyhow::{Context as _, ensure};
        use shenko_types::{
            commit::CommitRef,
            ids::{EntityId, LedgerSeq, RecordRevision},
            subject::{SubjectModelOutcome, SubjectStep, SubjectStepState},
        };

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        rt.block_on(async {
            let dir = std::env::temp_dir().join(format!(
                "shenko-api-reasoning-summary-{}",
                EntityId::new()
            ));
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
            }
            #[cfg(not(unix))]
            std::fs::create_dir_all(&dir)?;

            let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
            let agent = init_test_subject(&store)?;
            let (head, first) = store.load_subject(agent)?;
            let ledger_id = store.ledger.ledger_id();

            let seal_outcome = |raw_response: &str, stop_reason: &str| -> anyhow::Result<_> {
                let res_ref = store
                    .cas
                    .seal_object(b"", "text/plain", "model_results", "text", 1)?
                    .object;
                let outcome = SubjectModelOutcome {
                    schema_version: 3,
                    request_id: EntityId::new(),
                    result_ref: res_ref,
                    stop_reason: stop_reason.to_string(),
                    tool_calls: Vec::new(),
                    raw_response: raw_response.to_string(),
                    usage: None,
                };
                Ok(store
                    .cas
                    .seal_object(
                        &serde_json::to_vec(&outcome)?,
                        "application/json",
                        "model_outcomes",
                        "SubjectModelOutcome",
                        3,
                    )?
                    .object)
            };

            let out_present = seal_outcome(
                r#"{"choices":[{"message":{"content":"","reasoning_content":"先查台账再决定"}}]}"#,
                "tool_calls",
            )?;
            let out_absent = seal_outcome(
                concat!(
                    r#"{"choices":[{"delta":{"role":"assistant"}}]}"#, "\n",
                    r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
                ),
                "tool_calls",
            )?;
            let out_provider_empty = seal_outcome(
                r#"{"choices":[{"message":{"content":"","reasoning_content":null}}]}"#,
                "tool_calls",
            )?;
            let mut out_oversized = out_present.clone();
            out_oversized.bytes = 5 * 1024 * 1024;

            let mut s1 = first;
            s1.state = SubjectStepState::Committed;
            s1.model_outcome_ref = Some(out_present);
            s1.commit_ref = Some(CommitRef::new(ledger_id, LedgerSeq(1)));

            let make_committed = |step_no: u64, prev: EntityId, outcome_ref: Option<shenko_types::object::ObjectRef>| SubjectStep {
                step_id: EntityId::new(),
                branch_id: head.branch_id.clone(),
                step_no,
                expected_parent_commit: CommitRef::new(ledger_id, LedgerSeq(step_no - 1)),
                controller_epoch: head.controller_epoch,
                software_generation: head.software_generation.clone(),
                state: SubjectStepState::Committed,
                input_plan_ref: None,
                context_revision: None,
                active_request_id: None,
                active_attempt_id: None,
                model_result_ref: None,
                model_outcome_ref: outcome_ref,
                decision_ref: None,
                commit_ref: Some(CommitRef::new(ledger_id, LedgerSeq(step_no))),
                retry_reason_ref: None,
                record_revision: RecordRevision(1),
                created_by_step_id: Some(prev),
            };
            let s2 = make_committed(2, s1.step_id, Some(out_absent));
            let s3 = make_committed(3, s2.step_id, Some(out_provider_empty));
            let s4 = make_committed(4, s3.step_id, Some(out_oversized));
            let s5 = make_committed(5, s4.step_id, None);
            {
                let conn = rusqlite::Connection::open(dir.join("shenko.db"))?;
                conn.execute(
                    "UPDATE subject_steps SET state='committed', data=?1, updated_commit_seq=1 WHERE step_id=?2",
                    rusqlite::params![serde_json::to_string(&s1)?, s1.step_id.to_string()],
                )?;
                for step in [&s2, &s3, &s4, &s5] {
                    conn.execute(
                        "INSERT INTO subject_steps (step_id, branch_id, step_no, state, data, created_at, updated_commit_seq) \
                         VALUES (?1, ?2, ?3, 'committed', ?4, '2027-01-02T00:00:00Z', ?3)",
                        rusqlite::params![
                            step.step_id.to_string(),
                            head.branch_id.0.to_string(),
                            step.step_no as i64,
                            serde_json::to_string(step)?,
                        ],
                    )?;
                }
            }

            let state = ApiState::new().with_store(Arc::clone(&store));
            let Json(steps) = steps_handler(State(state.clone()), Query(StepsQuery::default())).await;
            ensure!(steps["available"] == true);
            let summary = &steps["reasoning_summary"];
            ensure!(summary["window_only"] == true);
            ensure!(summary["committed_steps"] == 5);
            ensure!(summary["committed_observable_steps"] == 3);
            ensure!(summary["committed_outcome_unreadable"] == 2);
            ensure!(summary["committed_with_reasoning"] == 1);
            ensure!(summary["committed_empty_reasoning"] == 2);
            let empty_rate = summary["committed_empty_reasoning_rate"]
                .as_f64()
                .context("committed_empty_reasoning_rate")?;
            ensure!((empty_rate - (2.0 / 3.0)).abs() < 1e-9, "got {empty_rate}");
            ensure!(summary["tool_calls_steps"] == 3);
            ensure!(summary["tool_calls_empty_reasoning"] == 2);
            let tc_rate = summary["tool_calls_empty_reasoning_rate"]
                .as_f64()
                .context("tool_calls_empty_reasoning_rate")?;
            ensure!((tc_rate - (2.0 / 3.0)).abs() < 1e-9, "got {tc_rate}");
            ensure!(summary["status_counts"]["present"] == 1);
            ensure!(summary["status_counts"]["provider_absent"] == 1);
            ensure!(summary["status_counts"]["provider_empty"] == 1);
            ensure!(summary["status_counts"]["outcome_oversized"] == 1);
            ensure!(summary["status_counts"]["outcome_missing"] == 1);
            ensure!(summary["source_counts"]["reasoning_content"] == 1);
            ensure!(summary["source_counts"]["none"] == 4);

            let items = steps["items"].as_array().context("items array")?;
            let step1 = items.iter().find(|item| item["step_no"] == 1).context("step 1")?;
            ensure!(step1["has_reasoning"] == true);
            ensure!(step1["reasoning_bytes"] == "先查台账再决定".len());
            ensure!(step1["reasoning_source"] == "reasoning_content");
            ensure!(step1["reasoning_status"] == "present");

            let step2 = items.iter().find(|item| item["step_no"] == 2).context("step 2")?;
            ensure!(step2["has_reasoning"] == false);
            ensure!(step2["reasoning_bytes"] == 0);
            ensure!(step2["reasoning_source"] == "none");
            ensure!(step2["reasoning_status"] == "provider_absent");

            let step3 = items.iter().find(|item| item["step_no"] == 3).context("step 3")?;
            ensure!(step3["reasoning_status"] == "provider_empty");

            let step4 = items.iter().find(|item| item["step_no"] == 4).context("step 4")?;
            ensure!(step4["reasoning_status"] == "outcome_oversized");

            let step5 = items.iter().find(|item| item["step_no"] == 5).context("step 5")?;
            ensure!(step5["reasoning_status"] == "outcome_missing");

            // `?summary=true` remains chronology-only (zero CAS reads, omits reasoning_summary).
            let Json(chrono_view) = steps_handler(
                State(state),
                Query(StepsQuery { limit: Some(10), summary: true }),
            ).await;
            ensure!(chrono_view["available"] == true);
            ensure!(chrono_view.get("reasoning_summary").is_none());

            drop(store);
            std::fs::remove_dir_all(dir)?;
            Ok(())
        })
    }
}
