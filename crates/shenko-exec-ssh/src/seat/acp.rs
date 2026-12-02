//! Managed Agent Client Protocol (ACP) coding seat adapter.
//!
//! Targets **ACP v2 (`protocolVersion: 2`)** as the primary standard with
//! explicit version negotiation and graceful compatibility when a peer only
//! implements **ACP v1 (`protocolVersion: 1`)**.
//!
//! Pinned primary-source schema:
//! - Repo: `agentclientprotocol/agent-client-protocol`
//! - Commit: `cf69bdd579bcf737bedb9be8ef6f7c379778fd57` (2026-12-01)
//! - `schema/v2/schema.json` SHA-256:
//!   `3a0c7df66747cde76f628e65ef9647bda4f59e2014427c03b253a7280c31f4e5`
//! - `schema/v2/meta.json` SHA-256:
//!   `5eac58a28615d399af1db8e3d636767a7e404f2df38c9668a1ba00b1989e0714`
//!
//! Pure ACP communication invariants:
//! - Single JSON-RPC 2.0 objects delimited by `\n` over owned stdio (never
//!   JSON-RPC batches; non-null string/integer request IDs only).
//! - Honest capability declaration: `capabilities: {}` on `initialize` — never
//!   advertises unimplemented client `fs`/`terminal`/`elicitation` callbacks
//!   (and respects v2 removal of v1 client `fs/*` and `terminal/*`).
//! - ACP v2 async prompt lifecycle: `session/prompt` returns `PromptResponse`
//!   (`{ messageId }`) on acceptance; foreground state (`running`/`idle`/
//!   `requires_action`/`unknown`), `stopReason`, and `background` snapshots
//!   arrive asynchronously via `session/update` (`state_update`).
//! - Uniform ID-based 3-state patch/upsert semantics on `session/update`:
//!   omitted = unchanged, explicit `null` = clear/reset, concrete value =
//!   replace, chunks append, `_meta` patches by top-level key, and unknown /
//!   `_`-prefixed variants are retained without dropping frames.
//! - Every `session/request_permission` becomes a durable `SeatQuestion`
//!   preserving exact `optionId`s and exact JSON-RPC `id` (string or integer);
//!   `allow: true` selects only an unambiguous `allow_once` option and never
//!   escalates silently to `allow_always`.

use super::managed_process::{ManagedProcess, ManagedWriteError, ManagedWriteState};
use crate::seat::{
    AnswerConfirmation, AnswerTransport, Confidence, ManagedCloseReceipt, PreflightRefusalKind,
    ProcessIdentity, QuestionKind, QuestionSourceKind, SeatAdapter, SeatAdapterId, SeatAnswer,
    SeatEffectPlan, SeatHandle, SeatObservation, SeatOption, SeatPreflight, SeatQuestionCandidate,
    SeatResponse, SeatWriteFence,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use shenko_store::SeatCapability;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{Mutex, oneshot},
};

/// Adapter version bound into durable seat records.
pub const ACP_ADAPTER_VERSION: &str = "acp-v2";
/// Primary ACP protocol version requested in `initialize`.
pub const ACP_PRIMARY_PROTOCOL_VERSION: u32 = 2;
/// Pinned upstream schema repository commit SHA.
pub const ACP_SCHEMA_COMMIT: &str = "cf69bdd579bcf737bedb9be8ef6f7c379778fd57";
/// Pinned `schema/v2/schema.json` SHA-256 digest.
pub const ACP_V2_SCHEMA_SHA256: &str =
    "3a0c7df66747cde76f628e65ef9647bda4f59e2014427c03b253a7280c31f4e5";
/// ACP v2 JSON-RPC error code for unsupported protocol version.
pub const ACP_ERR_UNSUPPORTED_PROTOCOL_VERSION: i64 = -32022;

const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_ENTITY_ITEMS: usize = 128;
const MAX_UNKNOWN_UPDATES: usize = 64;
const MAX_STDERR_LINES: usize = 32;

/// Structured ACP session lifecycle snapshot for `seat.observe` and `seat.acp`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpSessionLifecycle {
    pub initialized: bool,
    pub requested_protocol_version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub negotiated_protocol_version: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_methods: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_title: Option<String>,
    /// ACP v2 foreground state (`idle`, `running`, `requires_action`, `unknown`, or custom).
    pub foreground_state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_error: Option<Value>,
    pub accepted_prompts: u64,
    pub completed_turns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_accepted_message_id: Option<String>,
    /// ACP v2 `background` semantics:
    /// - `None`: agent omitted or sent `null` (background status unreported / unknown)
    /// - `Some(false)`: agent explicitly reported `background: []`
    /// - `Some(true)`: agent explicitly reported non-empty `background` work
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_active: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background_count: Option<usize>,
    /// True only when `foreground_state == "idle"` AND `background_active == Some(false)`.
    pub session_settled: bool,
    pub open_permission_count: usize,
    pub message_count: usize,
    pub thought_count: usize,
    pub tool_call_count: usize,
    pub plan_count: usize,
    pub transport_closed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_protocol_error: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_updates: Vec<String>,
}

impl Default for AcpSessionLifecycle {
    fn default() -> Self {
        Self {
            initialized: false,
            requested_protocol_version: ACP_PRIMARY_PROTOCOL_VERSION,
            negotiated_protocol_version: None,
            agent_name: None,
            agent_title: None,
            agent_version: None,
            auth_methods: Vec::new(),
            session_id: None,
            session_title: None,
            foreground_state: "unknown".into(),
            stop_reason: None,
            stop_error: None,
            accepted_prompts: 0,
            completed_turns: 0,
            last_accepted_message_id: None,
            background_active: None,
            background_count: None,
            session_settled: false,
            open_permission_count: 0,
            message_count: 0,
            thought_count: 0,
            tool_call_count: 0,
            plan_count: 0,
            transport_closed: false,
            last_protocol_error: None,
            unknown_updates: Vec::new(),
        }
    }
}

/// One upserted/chunked ACP message entity (`user_message`, `agent_message`, `agent_thought`, `session_message`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpMessageRecord {
    pub message_id: String,
    pub role: String,
    pub content: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

/// One upserted/chunked ACP tool call entity (`tool_call_update`, v1 `tool_call`, `tool_call_content_chunk`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpToolCallRecord {
    pub tool_call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub kind: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub content: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_input: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_output: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meta: Option<Map<String, Value>>,
}

/// One replaced ACP plan entity (`plan_update` / `plan_removed`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcpPlanRecord {
    pub plan_id: String,
    pub plan_type: String,
    pub raw: Value,
}

/// Complete observable ACP dialogue snapshot returned alongside lifecycle.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpDialogueSnapshot {
    pub lifecycle: AcpSessionLifecycle,
    pub messages: Vec<AcpMessageRecord>,
    pub thoughts: Vec<AcpMessageRecord>,
    pub tool_calls: Vec<AcpToolCallRecord>,
    pub plans: Vec<AcpPlanRecord>,
}

/// Result of submitting a prompt to an ACP seat.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AcpPromptOutcome {
    pub protocol_version: u32,
    pub request_id: String,
    /// `accepted` (v2 `PromptResponse` received with `messageId`),
    /// `sent_unconfirmed` (v1 prompt written; completion arrives asynchronously),
    /// `unknown` (write or acknowledgement uncertain after transport dispatch).
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AcpPermissionState {
    Open,
    Decided { outcome: String },
    Cancelled { reason: String },
}

#[derive(Default)]
struct State {
    lifecycle: AcpSessionLifecycle,
    agent_capabilities: Value,
    session_meta: Option<Map<String, Value>>,
    session_updated_at: Option<String>,
    available_commands: Vec<Value>,
    config_options: Vec<Value>,
    usage: Option<Value>,
    messages: BTreeMap<String, AcpMessageRecord>,
    message_order: Vec<String>,
    thoughts: BTreeMap<String, AcpMessageRecord>,
    thought_order: Vec<String>,
    tool_calls: BTreeMap<String, AcpToolCallRecord>,
    tool_call_order: Vec<String>,
    plans: BTreeMap<String, AcpPlanRecord>,
    questions: BTreeMap<String, SeatQuestionCandidate>,
    question_states: BTreeMap<String, AcpPermissionState>,
    /// JSON-RPC request ID key -> semantic question ID, for `$/cancel_request`.
    rpc_id_to_question: BTreeMap<String, String>,
    /// Client->agent JSON-RPC calls awaiting a response frame.
    pending_calls: BTreeMap<String, oneshot::Sender<Result<Value, Value>>>,
    /// In-flight v1 `session/prompt` request IDs (completed asynchronously by response frame).
    in_flight_v1_prompts: BTreeSet<String>,
    next_request_id: u64,
    observation_revision: u64,
    stderr_tail: Vec<String>,
}

/// A managed coding agent process speaking ACP v2 (with graceful v1 fallback) over stdio.
pub struct AcpSeat {
    inner: Arc<Inner>,
}

struct Inner {
    process: ManagedProcess,
    state: Arc<Mutex<State>>,
    command: Vec<String>,
    cwd: Option<String>,
    fallback_location_id: String,
}

impl AcpSeat {
    /// Spawn the ACP process, perform the `initialize` handshake (requesting
    /// `protocolVersion: 2`), and verify version compatibility.
    ///
    /// Does not automatically open a session so callers can choose
    /// `new_session`, `resume_session`, or `list_sessions` explicitly.
    pub async fn spawn_initialized(command: Vec<String>, cwd: Option<PathBuf>) -> Result<Self> {
        ensure!(!command.is_empty(), "acp seat requires a non-empty command argv");
        let cwd_str = cwd.as_ref().map(|p| p.to_string_lossy().to_string());
        let mut builder = Command::new(&command[0]);
        builder
            .args(&command[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = &cwd {
            builder.current_dir(dir);
        }
        let mut child = builder
            .spawn()
            .with_context(|| format!("failed to spawn ACP process: {}", command.join(" ")))?;
        let stdin = child.stdin.take().context("ACP process has no stdin")?;
        let stdout = child.stdout.take().context("ACP process has no stdout")?;
        let stderr = child.stderr.take().context("ACP process has no stderr")?;

        let state = Arc::new(Mutex::new(State::default()));
        let reader_state = Arc::clone(&state);
        let stdout_reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let result: Result<()> = async {
                while let Some(line) = lines.next_line().await? {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(value) => {
                            let mut st = reader_state.lock().await;
                            ingest_frame(&value, &mut st);
                        }
                        Err(err) => {
                            let mut st = reader_state.lock().await;
                            push_unknown(
                                &mut st,
                                format!("non-JSON stdout line ignored: {err}"),
                            );
                        }
                    }
                }
                Ok(())
            }
            .await;
            let mut st = reader_state.lock().await;
            st.lifecycle.transport_closed = true;
            if st.lifecycle.foreground_state == "running"
                || st.lifecycle.foreground_state == "requires_action"
            {
                st.lifecycle.foreground_state = "unknown".into();
                st.lifecycle.session_settled = false;
            }
            st.pending_calls.clear();
            st.observation_revision += 1;
            result
        });

        let stderr_state = Arc::clone(&state);
        let stderr_reader = tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Some(line) = lines.next_line().await? {
                let mut st = stderr_state.lock().await;
                if st.stderr_tail.len() >= MAX_STDERR_LINES {
                    st.stderr_tail.remove(0);
                }
                st.stderr_tail.push(line);
            }
            Ok(())
        });

        let fallback_location_id = format!("acp:{}", command.join(" "));
        let inner = Arc::new(Inner {
            process: ManagedProcess::new(child, stdin, vec![stdout_reader, stderr_reader]),
            state,
            command,
            cwd: cwd_str,
            fallback_location_id,
        });
        let seat = Self { inner };
        if let Err(err) = seat.initialize().await {
            return match seat.close().await {
                Ok(_) => Err(err),
                Err(close_err) => Err(err.context(format!(
                    "ACP initialization teardown also failed: {close_err:#}"
                ))),
            };
        }
        Ok(seat)
    }

    async fn initialize(&self) -> Result<()> {
        // ACP v2 InitializeRequest (schema/v2/schema.json):
        // required: protocolVersion, info; optional: capabilities.
        // Never advertise unimplemented client fs/terminal/elicitation callbacks.
        let params = json!({
            "protocolVersion": ACP_PRIMARY_PROTOCOL_VERSION,
            "info": {
                "name": "shenko",
                "title": "Shenko",
                "version": env!("CARGO_PKG_VERSION"),
            },
            "capabilities": {},
        });
        let result = match self.rpc_call("initialize", params, DEFAULT_RPC_TIMEOUT).await {
            Ok(result) => result,
            Err(RpcCallError::Remote(err_obj)) => {
                let code = err_obj.get("code").and_then(Value::as_i64);
                let msg = err_obj
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("initialize failed");
                let data = err_obj.get("data");
                if code == Some(ACP_ERR_UNSUPPORTED_PROTOCOL_VERSION) {
                    bail!(
                        "ACP peer rejected protocolVersion={ACP_PRIMARY_PROTOCOL_VERSION} (-32022 {msg}, data={data:?})"
                    );
                }
                bail!("ACP initialize failed (code={code:?}, message={msg}, data={data:?})");
            }
            Err(other) => return Err(other.into_anyhow("initialize")),
        };

        let version = result
            .get("protocolVersion")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .context("ACP initialize response missing valid integer protocolVersion")?;
        ensure!(
            matches!(version, 1 | 2),
            "ACP peer negotiated unsupported protocolVersion={version} (supported: [1, 2])"
        );

        let mut st = self.inner.state.lock().await;
        st.lifecycle.initialized = true;
        st.lifecycle.negotiated_protocol_version = Some(version);
        // v2 uses `info` + `capabilities`; v1 peers reply with `agentInfo` + `agentCapabilities`.
        let info = result.get("info").or_else(|| result.get("agentInfo"));
        if let Some(info_obj) = info.and_then(Value::as_object) {
            st.lifecycle.agent_name = info_obj
                .get("name")
                .and_then(Value::as_str)
                .map(str::to_owned);
            st.lifecycle.agent_title = info_obj
                .get("title")
                .and_then(Value::as_str)
                .map(str::to_owned);
            st.lifecycle.agent_version = info_obj
                .get("version")
                .and_then(Value::as_str)
                .map(str::to_owned);
        }
        st.agent_capabilities = result
            .get("capabilities")
            .or_else(|| result.get("agentCapabilities"))
            .cloned()
            .unwrap_or(Value::Object(Map::new()));
        if let Some(auth_methods) = result.get("authMethods").and_then(Value::as_array) {
            st.lifecycle.auth_methods = auth_methods
                .iter()
                .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
                .collect();
        }
        st.lifecycle.foreground_state = "idle".into();
        st.observation_revision += 1;
        Ok(())
    }

    /// Open a new ACP session (`session/new`) in `cwd`.
    pub async fn new_session(&self, cwd: &str, mcp_servers: Vec<Value>) -> Result<String> {
        ensure!(!cwd.is_empty(), "ACP session/new requires a non-empty cwd");
        let params = json!({
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        let result = self
            .rpc_call("session/new", params, DEFAULT_RPC_TIMEOUT)
            .await
            .map_err(|e| e.into_anyhow("session/new"))?;
        let session_id = result
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .context("ACP session/new response missing non-empty sessionId")?
            .to_string();
        let mut st = self.inner.state.lock().await;
        st.lifecycle.session_id = Some(session_id.clone());
        st.lifecycle.foreground_state = "idle".into();
        if let Some(opts) = result.get("configOptions").and_then(Value::as_array) {
            st.config_options = opts.clone();
        }
        if let Some(cmds) = result.get("availableCommands").and_then(Value::as_array) {
            st.available_commands = cmds.clone();
        }
        st.observation_revision += 1;
        Ok(session_id)
    }

    /// Resume an existing ACP session (`session/resume`).
    pub async fn resume_session(
        &self,
        session_id: &str,
        cwd: &str,
        mcp_servers: Vec<Value>,
    ) -> Result<Value> {
        ensure!(!session_id.is_empty(), "ACP session/resume requires non-empty sessionId");
        ensure!(!cwd.is_empty(), "ACP session/resume requires non-empty cwd");
        let params = json!({
            "sessionId": session_id,
            "cwd": cwd,
            "mcpServers": mcp_servers,
        });
        let result = self
            .rpc_call("session/resume", params, DEFAULT_RPC_TIMEOUT)
            .await
            .map_err(|e| e.into_anyhow("session/resume"))?;
        let mut st = self.inner.state.lock().await;
        st.lifecycle.session_id = Some(session_id.to_string());
        if let Some(opts) = result.get("configOptions").and_then(Value::as_array) {
            st.config_options = opts.clone();
        }
        if let Some(cmds) = result.get("availableCommands").and_then(Value::as_array) {
            st.available_commands = cmds.clone();
        }
        st.observation_revision += 1;
        Ok(result)
    }

    /// Query the peer's session list (`session/list`).
    pub async fn list_sessions(
        &self,
        cwd: Option<&str>,
        cursor: Option<&str>,
    ) -> Result<Value> {
        let mut params = Map::new();
        if let Some(cwd) = cwd {
            params.insert("cwd".into(), Value::String(cwd.to_string()));
        }
        if let Some(cursor) = cursor {
            params.insert("cursor".into(), Value::String(cursor.to_string()));
        }
        self.rpc_call("session/list", Value::Object(params), DEFAULT_RPC_TIMEOUT)
            .await
            .map_err(|e| e.into_anyhow("session/list"))
    }

    /// Send a user prompt (`session/prompt`) on the active session.
    ///
    /// - Under **ACP v2**: awaits the immediate `PromptResponse { messageId }`
    ///   acknowledgement (distinguishing prompt acceptance from foreground turn
    ///   completion and background work reported later via `state_update`).
    /// - Under **ACP v1**: writes `session/prompt` without blocking on turn
    ///   completion so interleaved `session/request_permission` requests can be
    ///   observed and answered via `seat.observe` / `seat.respond` without deadlock.
    pub async fn prompt(
        &self,
        text: &str,
        idempotency_key: Option<&str>,
    ) -> Result<AcpPromptOutcome> {
        let (session_id, version) = {
            let st = self.inner.state.lock().await;
            let sid = st
                .lifecycle
                .session_id
                .clone()
                .context("ACP seat has no open session; call session/new or session/resume first")?;
            let ver = st
                .lifecycle
                .negotiated_protocol_version
                .unwrap_or(ACP_PRIMARY_PROTOCOL_VERSION);
            (sid, ver)
        };

        let mut params = Map::new();
        params.insert("sessionId".into(), Value::String(session_id));
        params.insert(
            "prompt".into(),
            json!([{ "type": "text", "text": text }]),
        );
        if version >= 2
            && let Some(key) = idempotency_key
            && !key.is_empty()
        {
            params.insert("idempotencyKey".into(), Value::String(key.to_string()));
        }

        if version >= 2 {
            let req_id = self.next_request_id().await;
            let (tx, rx) = oneshot::channel();
            {
                let mut st = self.inner.state.lock().await;
                st.pending_calls.insert(req_id.clone(), tx);
            }
            let frame = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "session/prompt",
                "params": Value::Object(params),
            });
            if let Err(err) = self.inner.process.write_frame(&frame).await {
                self.inner.state.lock().await.pending_calls.remove(&req_id);
                if let Some(write_err) = err.downcast_ref::<ManagedWriteError>()
                    && write_err.state == ManagedWriteState::Unknown
                {
                    return Ok(AcpPromptOutcome {
                        protocol_version: version,
                        request_id: req_id,
                        status: "unknown".into(),
                        message_id: None,
                        detail: Some(write_err.to_string()),
                    });
                }
                return Err(err);
            }
            match tokio::time::timeout(DEFAULT_RPC_TIMEOUT, rx).await {
                Ok(Ok(Ok(result))) => {
                    let message_id = result
                        .get("messageId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    let mut st = self.inner.state.lock().await;
                    st.lifecycle.accepted_prompts += 1;
                    st.lifecycle.last_accepted_message_id = message_id.clone();
                    if st.lifecycle.foreground_state == "idle" {
                        st.lifecycle.foreground_state = "running".into();
                    }
                    st.lifecycle.session_settled = false;
                    st.observation_revision += 1;
                    Ok(AcpPromptOutcome {
                        protocol_version: version,
                        request_id: req_id,
                        status: "accepted".into(),
                        message_id,
                        detail: Some(
                            "ACP v2 session/prompt accepted (foreground/background progress arrives asynchronously via session/update state_update)"
                                .into(),
                        ),
                    })
                }
                Ok(Ok(Err(err_obj))) => {
                    let mut st = self.inner.state.lock().await;
                    st.lifecycle.last_protocol_error = Some(err_obj.to_string());
                    bail!("ACP v2 session/prompt rejected: {err_obj}");
                }
                Ok(Err(_)) => Ok(AcpPromptOutcome {
                    protocol_version: version,
                    request_id: req_id,
                    status: "unknown".into(),
                    message_id: None,
                    detail: Some(
                        "ACP stdout closed after writing session/prompt; acceptance is unknown"
                            .into(),
                    ),
                }),
                Err(_) => {
                    self.inner.state.lock().await.pending_calls.remove(&req_id);
                    Ok(AcpPromptOutcome {
                        protocol_version: version,
                        request_id: req_id,
                        status: "unknown".into(),
                        message_id: None,
                        detail: Some(
                            "timed out waiting for ACP v2 session/prompt acceptance; remote state is unknown"
                                .into(),
                        ),
                    })
                }
            }
        } else {
            // ACP v1 peer: session/prompt blocks until turn completion (and may emit
            // session/request_permission before replying), so dispatch asynchronously.
            let req_id = self.next_request_id().await;
            {
                let mut st = self.inner.state.lock().await;
                st.in_flight_v1_prompts.insert(req_id.clone());
                st.lifecycle.foreground_state = "running".into();
                st.lifecycle.session_settled = false;
                st.observation_revision += 1;
            }
            let frame = json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "session/prompt",
                "params": Value::Object(params),
            });
            if let Err(err) = self.inner.process.write_frame(&frame).await {
                if let Some(write_err) = err.downcast_ref::<ManagedWriteError>()
                    && write_err.state == ManagedWriteState::NotSent
                {
                    let mut st = self.inner.state.lock().await;
                    st.in_flight_v1_prompts.remove(&req_id);
                }
                return Err(err);
            }
            Ok(AcpPromptOutcome {
                protocol_version: version,
                request_id: req_id,
                status: "sent_unconfirmed".into(),
                message_id: None,
                detail: Some(
                    "ACP v1 session/prompt written to stdin; permission requests and turn completion arrive asynchronously"
                        .into(),
                ),
            })
        }
    }

    /// Send `session/cancel` notification to cancel active work on the current session.
    pub async fn cancel(&self) -> Result<()> {
        let session_id = {
            let st = self.inner.state.lock().await;
            st.lifecycle
                .session_id
                .clone()
                .context("ACP seat has no open session to cancel")?
        };
        let frame = json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        });
        self.inner.process.write_frame(&frame).await
    }

    /// Return the current session ID if `session/new` or `session/resume` succeeded.
    pub async fn session_id(&self) -> Option<String> {
        self.inner.state.lock().await.lifecycle.session_id.clone()
    }

    /// Return the current structured ACP session lifecycle snapshot.
    pub async fn session_lifecycle(&self) -> AcpSessionLifecycle {
        let st = self.inner.state.lock().await;
        snapshot_lifecycle(&st)
    }

    /// Return the full structured ACP dialogue snapshot (lifecycle, messages, thoughts, tool calls, plans).
    pub async fn dialogue_snapshot(&self) -> AcpDialogueSnapshot {
        let st = self.inner.state.lock().await;
        let messages = st
            .message_order
            .iter()
            .filter_map(|id| st.messages.get(id).cloned())
            .collect();
        let thoughts = st
            .thought_order
            .iter()
            .filter_map(|id| st.thoughts.get(id).cloned())
            .collect();
        let tool_calls = st
            .tool_call_order
            .iter()
            .filter_map(|id| st.tool_calls.get(id).cloned())
            .collect();
        let plans = st.plans.values().cloned().collect();
        AcpDialogueSnapshot {
            lifecycle: snapshot_lifecycle(&st),
            messages,
            thoughts,
            tool_calls,
            plans,
        }
    }

    /// Stop the managed ACP process and join its stdio readers cleanly.
    /// Sends best-effort `session/close` before shutting down stdin when a
    /// session is open and the transport is still live.
    pub async fn close(&self) -> Result<ManagedCloseReceipt> {
        let session_id = self.inner.state.lock().await.lifecycle.session_id.clone();
        if let Some(sid) = session_id
            && self.inner.process.transport_live().await.unwrap_or(false)
        {
            let _ = self
                .rpc_call(
                    "session/close",
                    json!({ "sessionId": sid }),
                    Duration::from_secs(2),
                )
                .await;
        }
        self.inner.process.close().await
    }

    async fn next_request_id(&self) -> String {
        let mut st = self.inner.state.lock().await;
        st.next_request_id += 1;
        format!("shenko-acp-{}", st.next_request_id)
    }

    async fn rpc_call(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> std::result::Result<Value, RpcCallError> {
        let req_id = self.next_request_id().await;
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.inner.state.lock().await;
            st.pending_calls.insert(req_id.clone(), tx);
        }
        let frame = json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": method,
            "params": params,
        });
        if let Err(err) = self.inner.process.write_frame(&frame).await {
            self.inner.state.lock().await.pending_calls.remove(&req_id);
            return Err(RpcCallError::Transport(err));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(Ok(result))) => Ok(result),
            Ok(Ok(Err(err_obj))) => Err(RpcCallError::Remote(err_obj)),
            Ok(Err(_)) => Err(RpcCallError::Closed),
            Err(_) => {
                self.inner.state.lock().await.pending_calls.remove(&req_id);
                Err(RpcCallError::Timeout)
            }
        }
    }

    async fn current_location_id(&self) -> String {
        self.inner
            .state
            .lock()
            .await
            .lifecycle
            .session_id
            .clone()
            .unwrap_or_else(|| self.inner.fallback_location_id.clone())
    }
}

enum RpcCallError {
    Transport(anyhow::Error),
    Remote(Value),
    Closed,
    Timeout,
}

impl RpcCallError {
    fn into_anyhow(self, method: &str) -> anyhow::Error {
        match self {
            Self::Transport(err) => err,
            Self::Remote(err_obj) => anyhow!("ACP {method} returned error: {err_obj}"),
            Self::Closed => anyhow!("ACP transport closed while awaiting {method} response"),
            Self::Timeout => anyhow!("timed out awaiting ACP {method} response"),
        }
    }
}

fn snapshot_lifecycle(st: &State) -> AcpSessionLifecycle {
    let mut lc = st.lifecycle.clone();
    lc.open_permission_count = st
        .question_states
        .values()
        .filter(|s| matches!(s, AcpPermissionState::Open))
        .count();
    lc.message_count = st.messages.len();
    lc.thought_count = st.thoughts.len();
    lc.tool_call_count = st.tool_calls.len();
    lc.plan_count = st.plans.len();
    lc
}

/// Convert a non-null JSON-RPC ID (String or Number) to a stable map key.
fn rpc_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(s) if !s.is_empty() => Some(format!("s:{s}")),
        Value::Number(n) => Some(format!("n:{n}")),
        _ => None,
    }
}

/// Apply ACP v2 3-state `_meta` patch semantics:
/// - omitted (`None`) => unchanged
/// - explicit `Some(Value::Null)` => clear
/// - `Some(Value::Object(patch))` => patch top-level keys (`null` removes key, value replaces)
fn apply_meta_patch(target: &mut Option<Map<String, Value>>, patch: Option<&Value>) {
    match patch {
        None => {}
        Some(Value::Null) => *target = None,
        Some(Value::Object(map)) => {
            let dest = target.get_or_insert_with(Map::new);
            for (k, v) in map {
                if v.is_null() {
                    dest.remove(k);
                } else {
                    dest.insert(k.clone(), v.clone());
                }
            }
        }
        Some(_) => {}
    }
}

fn push_bounded_id(order: &mut Vec<String>, map_remove: impl FnOnce(&str), id: &str) {
    if !order.iter().any(|existing| existing == id) {
        if order.len() >= MAX_ENTITY_ITEMS {
            let oldest = order.remove(0);
            map_remove(&oldest);
        }
        order.push(id.to_string());
    }
}

fn push_unknown(st: &mut State, note: String) {
    if st.lifecycle.unknown_updates.len() >= MAX_UNKNOWN_UPDATES {
        st.lifecycle.unknown_updates.remove(0);
    }
    st.lifecycle.unknown_updates.push(note);
}

/// Fold one incoming JSON-RPC 2.0 frame from stdout into adapter state.
fn ingest_frame(value: &Value, st: &mut State) {
    // Reject JSON-RPC batches (forbidden in ACP v2).
    if value.is_array() {
        push_unknown(st, "ignored unsupported JSON-RPC batch frame".into());
        st.observation_revision += 1;
        return;
    }
    let Some(obj) = value.as_object() else {
        return;
    };

    let method = obj.get("method").and_then(Value::as_str);
    let id = obj.get("id");

    // 1. JSON-RPC response to a client->agent call (no `method`, non-null `id`).
    if method.is_none()
        && let Some(id_val) = id
    {
        let Some(id_str) = id_val.as_str() else {
            return;
        };
        if let Some(tx) = st.pending_calls.remove(id_str) {
            if let Some(err) = obj.get("error") {
                let _ = tx.send(Err(err.clone()));
            } else {
                let _ = tx.send(Ok(obj.get("result").cloned().unwrap_or(Value::Null)));
            }
            return;
        }
        // Async completion of an in-flight ACP v1 `session/prompt`.
        if st.in_flight_v1_prompts.remove(id_str) {
            st.lifecycle.accepted_prompts += 1;
            st.lifecycle.completed_turns += 1;
            st.lifecycle.foreground_state = "idle".into();
            if let Some(err) = obj.get("error") {
                st.lifecycle.stop_reason = Some("error".into());
                st.lifecycle.stop_error = Some(err.clone());
                st.lifecycle.last_protocol_error = Some(err.to_string());
            } else if let Some(res) = obj.get("result") {
                st.lifecycle.stop_reason = res
                    .get("stopReason")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                st.lifecycle.stop_error = None;
            }
            // v1 does not report background activity snapshots, so background_active remains None.
            st.lifecycle.session_settled = false;
            st.observation_revision += 1;
        }
        return;
    }

    let Some(method) = method else {
        return;
    };
    let params = obj.get("params").unwrap_or(&Value::Null);

    match method {
        "session/update" => {
            if let Some(update) = params.get("update") {
                ingest_session_update(update, st);
            }
            st.observation_revision += 1;
        }
        "session/request_permission" => {
            if let Some(id_val) = id
                && let Some(key) = rpc_id_key(id_val)
                && let Some(question) = question_from_permission_request(id_val, &key, params)
            {
                let qid = question.question_id.clone();
                st.questions.insert(qid.clone(), question);
                st.question_states
                    .insert(qid.clone(), AcpPermissionState::Open);
                st.rpc_id_to_question.insert(key, qid);
                st.observation_revision += 1;
            } else {
                push_unknown(
                    st,
                    "ignored malformed session/request_permission (missing valid id or options)"
                        .into(),
                );
            }
        }
        "$/cancel_request" => {
            if let Some(req_id) = params.get("requestId")
                && let Some(key) = rpc_id_key(req_id)
                && let Some(qid) = st.rpc_id_to_question.get(&key).cloned()
                && matches!(st.question_states.get(&qid), Some(AcpPermissionState::Open))
            {
                st.question_states.insert(
                    qid,
                    AcpPermissionState::Cancelled {
                        reason: "peer sent $/cancel_request".into(),
                    },
                );
                st.observation_revision += 1;
            }
        }
        other => {
            // Forward-compatible handling for custom `_`-prefixed or future notifications/requests.
            push_unknown(st, format!("unhandled ACP method: {other}"));
            st.observation_revision += 1;
        }
    }
}

fn ingest_session_update(update: &Value, st: &mut State) {
    let Some(obj) = update.as_object() else {
        return;
    };
    let Some(kind) = obj.get("sessionUpdate").and_then(Value::as_str) else {
        return;
    };

    match kind {
        "state_update" => ingest_state_update(obj, st),
        "user_message" => upsert_message(obj, "user", false, st),
        "user_message_chunk" => append_message_chunk(obj, "user", false, st),
        "agent_message" => upsert_message(obj, "agent", false, st),
        "agent_message_chunk" => append_message_chunk(obj, "agent", false, st),
        "agent_thought" => upsert_message(obj, "thought", true, st),
        "agent_thought_chunk" => append_message_chunk(obj, "thought", true, st),
        "session_message" => upsert_message(obj, "session", false, st),
        "session_message_chunk" => append_message_chunk(obj, "session", false, st),
        "tool_call_update" | "tool_call" => upsert_tool_call(obj, st),
        "tool_call_content_chunk" => append_tool_call_chunk(obj, st),
        "plan_update" => {
            if let Some(plan) = obj.get("plan")
                && let Some(plan_id) = plan.get("planId").and_then(Value::as_str)
            {
                let plan_type = plan
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string();
                st.plans.insert(
                    plan_id.to_string(),
                    AcpPlanRecord {
                        plan_id: plan_id.to_string(),
                        plan_type,
                        raw: plan.clone(),
                    },
                );
            }
        }
        "plan_removed" => {
            if let Some(plan_id) = obj.get("planId").and_then(Value::as_str) {
                st.plans.remove(plan_id);
            }
        }
        "plan" => {
            // ACP v1 plan replacement (no planId; store under "v1-default").
            st.plans.insert(
                "v1-default".into(),
                AcpPlanRecord {
                    plan_id: "v1-default".into(),
                    plan_type: "v1_plan".into(),
                    raw: update.clone(),
                },
            );
        }
        "session_info_update" => {
            if let Some(title_val) = obj.get("title") {
                st.lifecycle.session_title = title_val.as_str().map(str::to_owned);
            }
            if let Some(updated_val) = obj.get("updatedAt") {
                st.session_updated_at = updated_val.as_str().map(str::to_owned);
            }
            apply_meta_patch(&mut st.session_meta, obj.get("_meta"));
        }
        "available_commands_update" => {
            if let Some(cmds) = obj.get("availableCommands").and_then(Value::as_array) {
                st.available_commands = cmds.clone();
            }
        }
        "config_option_update" => {
            if let Some(opts) = obj.get("configOptions").and_then(Value::as_array) {
                st.config_options = opts.clone();
            }
        }
        "usage_update" => {
            st.usage = Some(update.clone());
        }
        "notice" | "replay_complete" | "terminal_update" | "terminal_output_chunk"
        | "compaction_update" | "compaction_summary_chunk" | "subagent_update" => {
            // Valid ACP v2 updates acknowledged without dropping stream.
        }
        other => {
            push_unknown(st, format!("unknown sessionUpdate: {other}"));
        }
    }
}

fn ingest_state_update(obj: &Map<String, Value>, st: &mut State) {
    let prev_state = st.lifecycle.foreground_state.clone();
    let new_state = obj
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown")
        .to_string();

    // Per schema/v2 IdleStateUpdate: repeated idle snapshots MUST NOT be
    // counted as new turn completions; only a transition from active work into
    // `idle` increments `completed_turns`.
    let was_active = matches!(prev_state.as_str(), "running" | "requires_action");
    if new_state == "idle" && was_active {
        st.lifecycle.completed_turns += 1;
    }
    st.lifecycle.foreground_state = new_state.clone();

    if new_state == "idle" {
        // Omitted or null `stopReason` means agent did not report one.
        st.lifecycle.stop_reason = obj
            .get("stopReason")
            .and_then(Value::as_str)
            .map(str::to_owned);
        st.lifecycle.stop_error = obj.get("error").filter(|v| !v.is_null()).cloned();
    } else {
        st.lifecycle.stop_reason = None;
        st.lifecycle.stop_error = None;
    }

    // Per schema/v2 BackgroundWork semantics:
    // - omitted or null => unreported (`None`, NOT proof of zero background work)
    // - [] => explicitly zero background work (`Some(false)`, count `Some(0)`)
    // - non-empty array => background work active (`Some(true)`, count `Some(n)`)
    match obj.get("background") {
        Some(Value::Array(items)) => {
            st.lifecycle.background_count = Some(items.len());
            st.lifecycle.background_active = Some(!items.is_empty());
        }
        None | Some(Value::Null) => {
            st.lifecycle.background_count = None;
            st.lifecycle.background_active = None;
        }
        Some(_) => {
            st.lifecycle.background_count = None;
            st.lifecycle.background_active = None;
        }
    }

    st.lifecycle.session_settled =
        new_state == "idle" && st.lifecycle.background_active == Some(false);
}

fn upsert_message(obj: &Map<String, Value>, role: &str, is_thought: bool, st: &mut State) {
    let message_id = obj
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let (map, order) = if is_thought {
        (&mut st.thoughts, &mut st.thought_order)
    } else {
        (&mut st.messages, &mut st.message_order)
    };
    push_bounded_id(order, |oldest| {
        map.remove(oldest);
    }, &message_id);
    let entry = map.entry(message_id.clone()).or_insert_with(|| AcpMessageRecord {
        message_id,
        role: role.to_string(),
        content: Vec::new(),
        meta: None,
    });
    // 3-state patch on `content`: omitted = unchanged, null/[] = clear, array = replace.
    if let Some(content_val) = obj.get("content") {
        match content_val {
            Value::Null => entry.content.clear(),
            Value::Array(items) => entry.content = items.clone(),
            _ => {}
        }
    }
    apply_meta_patch(&mut entry.meta, obj.get("_meta"));
}

fn append_message_chunk(obj: &Map<String, Value>, role: &str, is_thought: bool, st: &mut State) {
    let Some(chunk) = obj.get("content") else {
        return;
    };
    let message_id = obj
        .get("messageId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    let (map, order) = if is_thought {
        (&mut st.thoughts, &mut st.thought_order)
    } else {
        (&mut st.messages, &mut st.message_order)
    };
    push_bounded_id(order, |oldest| {
        map.remove(oldest);
    }, &message_id);
    let entry = map.entry(message_id.clone()).or_insert_with(|| AcpMessageRecord {
        message_id,
        role: role.to_string(),
        content: Vec::new(),
        meta: None,
    });
    // Coalesce consecutive plain text chunks to keep memory bounded and transcripts readable.
    if let (Some(Value::Object(last)), Value::Object(next)) = (entry.content.last_mut(), chunk)
        && last.get("type").and_then(Value::as_str) == Some("text")
        && next.get("type").and_then(Value::as_str) == Some("text")
        && let (Some(Value::String(prev_text)), Some(Value::String(add_text))) =
            (last.get_mut("text"), next.get("text"))
    {
        prev_text.push_str(add_text);
        return;
    }
    entry.content.push(chunk.clone());
}

fn upsert_tool_call(obj: &Map<String, Value>, st: &mut State) {
    let Some(tool_call_id) = obj.get("toolCallId").and_then(Value::as_str) else {
        return;
    };
    push_bounded_id(
        &mut st.tool_call_order,
        |oldest| {
            st.tool_calls.remove(oldest);
        },
        tool_call_id,
    );
    let entry = st
        .tool_calls
        .entry(tool_call_id.to_string())
        .or_insert_with(|| AcpToolCallRecord {
            tool_call_id: tool_call_id.to_string(),
            name: None,
            title: None,
            kind: "other".into(),
            status: "pending".into(),
            content: Vec::new(),
            raw_input: None,
            raw_output: None,
            meta: None,
        });
    if let Some(v) = obj.get("name") {
        entry.name = v.as_str().map(str::to_owned);
    }
    if let Some(v) = obj.get("title") {
        entry.title = v.as_str().map(str::to_owned);
    }
    if let Some(v) = obj.get("kind") {
        entry.kind = v.as_str().unwrap_or("other").to_string();
    }
    if let Some(v) = obj.get("status") {
        entry.status = v.as_str().unwrap_or("pending").to_string();
    }
    if let Some(v) = obj.get("content") {
        match v {
            Value::Null => entry.content.clear(),
            Value::Array(items) => entry.content = items.clone(),
            _ => {}
        }
    }
    if let Some(v) = obj.get("rawInput") {
        entry.raw_input = if v.is_null() { None } else { Some(v.clone()) };
    }
    if let Some(v) = obj.get("rawOutput") {
        entry.raw_output = if v.is_null() { None } else { Some(v.clone()) };
    }
    apply_meta_patch(&mut entry.meta, obj.get("_meta"));
}

fn append_tool_call_chunk(obj: &Map<String, Value>, st: &mut State) {
    let Some(tool_call_id) = obj.get("toolCallId").and_then(Value::as_str) else {
        return;
    };
    let Some(chunk) = obj.get("content") else {
        return;
    };
    push_bounded_id(
        &mut st.tool_call_order,
        |oldest| {
            st.tool_calls.remove(oldest);
        },
        tool_call_id,
    );
    let entry = st
        .tool_calls
        .entry(tool_call_id.to_string())
        .or_insert_with(|| AcpToolCallRecord {
            tool_call_id: tool_call_id.to_string(),
            name: None,
            title: None,
            kind: "other".into(),
            status: "pending".into(),
            content: Vec::new(),
            raw_input: None,
            raw_output: None,
            meta: None,
        });
    entry.content.push(chunk.clone());
}

/// Convert an incoming `session/request_permission` (ACP v2 or v1) into a
/// durable [`SeatQuestionCandidate`].
fn question_from_permission_request(
    rpc_id: &Value,
    rpc_key: &str,
    params: &Value,
) -> Option<SeatQuestionCandidate> {
    let raw_options = params.get("options")?.as_array()?;
    let mut name_counts: BTreeMap<String, usize> = BTreeMap::new();
    for opt in raw_options {
        if let Some(name) = opt.get("name").and_then(Value::as_str) {
            *name_counts.entry(name.to_string()).or_default() += 1;
        }
    }
    let mut name_seen: BTreeMap<String, usize> = BTreeMap::new();
    let mut options = Vec::with_capacity(raw_options.len());
    for opt in raw_options {
        let option_id = opt.get("optionId").and_then(Value::as_str)?.to_string();
        let label = opt.get("name").and_then(Value::as_str)?.to_string();
        let kind = opt
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("other")
            .to_string();
        let total = name_counts.get(&label).copied().unwrap_or(1);
        let meaning = if total > 1 {
            let idx = name_seen.entry(label.clone()).or_default();
            *idx += 1;
            Some(format!("{kind} (option #{idx}/{total})"))
        } else {
            Some(kind)
        };
        options.push(SeatOption {
            option_id: option_id.clone(),
            label,
            meaning,
            native_value: Some(option_id),
        });
    }

    // ACP v2 has `title`, optional `description`, and optional `subject` (`tool_call` | `command` | other).
    // ACP v1 has `toolCall` directly under params.
    let v2_title = params.get("title").and_then(Value::as_str);
    let v2_desc = params.get("description").and_then(Value::as_str);
    let subject = params.get("subject");
    let v1_tool_call = params.get("toolCall");

    let mut native_tool_use_id = None;
    let mut parts: Vec<String> = Vec::new();
    let title: Option<String>;

    if let Some(t) = v2_title {
        title = Some(t.to_string());
        parts.push(t.to_string());
    } else if let Some(tc_title) = v1_tool_call
        .and_then(|tc| tc.get("title"))
        .and_then(Value::as_str)
    {
        title = Some(tc_title.to_string());
        parts.push(tc_title.to_string());
    } else {
        title = Some("Permission required".into());
        parts.push("Permission required".into());
    }

    if let Some(desc) = v2_desc
        && !desc.trim().is_empty()
    {
        parts.push(desc.trim().to_string());
    }

    if let Some(subj) = subject.and_then(Value::as_object) {
        match subj.get("type").and_then(Value::as_str) {
            Some("command") => {
                if let Some(cmd) = subj.get("command").and_then(Value::as_str) {
                    let cwd = subj.get("cwd").and_then(Value::as_str).unwrap_or("");
                    if cwd.is_empty() {
                        parts.push(format!("Command: {cmd}"));
                    } else {
                        parts.push(format!("Command: {cmd} (cwd: {cwd})"));
                    }
                }
                native_tool_use_id = subj
                    .get("toolCallId")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
            Some("tool_call") => {
                if let Some(tc) = subj.get("toolCall") {
                    native_tool_use_id = tc
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                    if let Some(raw_in) = tc.get("rawInput")
                        && !raw_in.is_null()
                    {
                        parts.push(format!("Input: {raw_in}"));
                    }
                }
            }
            Some(other_type) => {
                parts.push(format!("Subject ({other_type}): {}", Value::Object(subj.clone())));
            }
            None => {}
        }
    } else if let Some(tc) = v1_tool_call {
        native_tool_use_id = tc
            .get("toolCallId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        if let Some(raw_in) = tc.get("rawInput")
            && !raw_in.is_null()
        {
            parts.push(format!("Input: {raw_in}"));
        }
    }

    let native_payload = json!({
        "rpc_id": rpc_id,
        "params": params,
    });

    Some(SeatQuestionCandidate {
        question_id: format!("acp-perm:{rpc_key}"),
        source_kind: QuestionSourceKind::NativeRpc,
        question_kind: QuestionKind::ToolPermission,
        native_request_id: Some(rpc_key.to_string()),
        native_tool_use_id,
        native_payload: Some(native_payload),
        title,
        text: parts.join("\n"),
        options,
        selected_option: None,
        confidence: Confidence::high("ACP session/request_permission structured JSON-RPC request"),
        unknown: Vec::new(),
        observed_screen_revision: 0,
        expires_at_ms: None,
    })
}

/// Build the exact ACP `RequestPermissionResponse` JSON-RPC 2.0 frame.
///
/// Strict non-escalation rules:
/// - Explicit `option_id` must match an advertised `optionId` verbatim.
/// - `allow: Some(true)` selects ONLY an unambiguous `kind == "allow_once"`
///   option; never escalates silently to `allow_always`.
/// - `allow: Some(false)` selects an unambiguous `kind == "reject_once"` option,
///   or returns `outcome: "cancelled"` if none exists (never escalates silently
///   to `reject_always`).
fn build_permission_response(
    question: &SeatQuestionCandidate,
    answer: &SeatAnswer,
) -> Option<Value> {
    let payload = question.native_payload.as_ref()?;
    let rpc_id = payload.get("rpc_id")?;
    if rpc_id.is_null() {
        return None;
    }
    let raw_options = payload
        .get("params")
        .and_then(|p| p.get("options"))
        .and_then(Value::as_array);

    let outcome = if let Some(option_id) = &answer.option_id {
        let matched = question
            .options
            .iter()
            .find(|opt| opt.option_id == *option_id || opt.native_value.as_deref() == Some(option_id))?;
        let chosen = matched
            .native_value
            .as_deref()
            .unwrap_or(&matched.option_id);
        json!({ "outcome": "selected", "optionId": chosen })
    } else {
        let allow = answer.allow?;
        let target_kind = if allow { "allow_once" } else { "reject_once" };
        let matching_ids: Vec<&str> = raw_options
            .into_iter()
            .flatten()
            .filter(|o| o.get("kind").and_then(Value::as_str) == Some(target_kind))
            .filter_map(|o| o.get("optionId").and_then(Value::as_str))
            .collect();
        if matching_ids.len() == 1 {
            json!({ "outcome": "selected", "optionId": matching_ids[0] })
        } else if !allow {
            json!({ "outcome": "cancelled" })
        } else {
            // Never guess or escalate `allow: true` to `allow_always`.
            return None;
        }
    };

    Some(json!({
        "jsonrpc": "2.0",
        "id": rpc_id,
        "result": {
            "outcome": outcome,
        },
    }))
}

fn render_dialogue_summary(st: &State) -> String {
    let mut lines = Vec::new();
    let lc = &st.lifecycle;
    lines.push(format!(
        "ACP v{} (session={:?}, state={}, stop_reason={:?}, accepted={}, completed={}, bg={:?}, settled={})",
        lc.negotiated_protocol_version.unwrap_or(0),
        lc.session_id,
        lc.foreground_state,
        lc.stop_reason,
        lc.accepted_prompts,
        lc.completed_turns,
        lc.background_count,
        lc.session_settled,
    ));
    for id in st.message_order.iter().rev().take(6).rev() {
        if let Some(msg) = st.messages.get(id) {
            let text: String = msg
                .content
                .iter()
                .filter_map(|b| b.get("text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("");
            if !text.is_empty() {
                lines.push(format!("[{}:{}] {}", msg.role, msg.message_id, text));
            }
        }
    }
    for id in st.tool_call_order.iter().rev().take(6).rev() {
        if let Some(tc) = st.tool_calls.get(id) {
            lines.push(format!(
                "[tool:{} kind={} status={}] {}",
                tc.tool_call_id,
                tc.kind,
                tc.status,
                tc.title.as_deref().or(tc.name.as_deref()).unwrap_or("")
            ));
        }
    }
    lines.join("\n")
}

#[async_trait]
impl SeatAdapter for AcpSeat {
    fn adapter_id(&self) -> SeatAdapterId {
        SeatAdapterId::Acp
    }

    fn adapter_version(&self) -> &str {
        ACP_ADAPTER_VERSION
    }

    fn capability(&self) -> SeatCapability {
        SeatCapability {
            screen_observation: false,
            structured_questions: true,
            structured_answers: true,
            steer: true,
            interrupt: true,
            resume: true,
            notes: vec![
                "ACP v2 primary protocol (schema/v2/schema.json @ cf69bdd5) with explicit version negotiation for v1 peers".into(),
                "Honest capabilities: client advertises {} (no unimplemented fs/terminal/elicitation callbacks)".into(),
                "Permissions map exact optionId; allow=true only selects unambiguous allow_once and never escalates silently".into(),
                "Writing a JSON-RPC frame proves stdio transport delivery only, not remote acceptance".into(),
            ],
        }
    }

    async fn discover(&self) -> Result<Vec<SeatHandle>> {
        let location_id = self.current_location_id().await;
        let session_id = self.session_id().await;
        Ok(vec![SeatHandle {
            location_id,
            adapter: SeatAdapterId::Acp,
            adapter_version: ACP_ADAPTER_VERSION.into(),
            host: "local".into(),
            cwd: self.inner.cwd.clone(),
            remote_session_id: session_id,
            current_command: Some(self.inner.command.join(" ")),
            process_identity: Some(ProcessIdentity {
                pid: self.inner.process.process_id(),
                start_token: None,
                executable: Some(self.inner.command.join(" ")),
            }),
        }])
    }

    async fn transport_live(&self, _seat: &SeatHandle) -> Result<bool> {
        self.inner.process.transport_live().await
    }

    async fn observe(&self, _seat: &SeatHandle) -> Result<SeatObservation> {
        let live = self.inner.process.transport_live().await.unwrap_or(false);
        let st = self.inner.state.lock().await;
        let questions: Vec<SeatQuestionCandidate> = st
            .questions
            .values()
            .filter(|q| matches!(st.question_states.get(&q.question_id), Some(AcpPermissionState::Open)))
            .cloned()
            .collect();
        let mut unknown = Vec::new();
        if !st.lifecycle.initialized {
            unknown.push("ACP handshake not initialized".into());
        }
        if st.lifecycle.negotiated_protocol_version == Some(1) {
            unknown.push("peer negotiated ACP v1 (no v2 state_update or background work snapshots)".into());
        } else if st.lifecycle.background_active.is_none() {
            unknown.push("ACP peer omitted background work snapshot; background activity unknown".into());
        }
        if !live || st.lifecycle.transport_closed {
            unknown.push("ACP child process transport is closed".into());
        }
        if let Some(err) = &st.lifecycle.last_protocol_error {
            unknown.push(format!("last ACP protocol error: {err}"));
        }
        if !st.stderr_tail.is_empty() {
            unknown.push(format!("ACP stderr tail: {}", st.stderr_tail.join(" | ")));
        }
        let location_id = st
            .lifecycle
            .session_id
            .clone()
            .unwrap_or_else(|| self.inner.fallback_location_id.clone());
        let summary = render_dialogue_summary(&st);
        Ok(SeatObservation {
            seat: SeatHandle {
                location_id,
                adapter: SeatAdapterId::Acp,
                adapter_version: ACP_ADAPTER_VERSION.into(),
                host: "local".into(),
                cwd: self.inner.cwd.clone(),
                remote_session_id: st.lifecycle.session_id.clone(),
                current_command: Some(self.inner.command.join(" ")),
                process_identity: Some(ProcessIdentity {
                    pid: self.inner.process.process_id(),
                    start_token: None,
                    executable: Some(self.inner.command.join(" ")),
                }),
            },
            observation_revision: st.observation_revision,
            observed_at: chrono::Utc::now(),
            screen: None,
            screen_text: summary,
            questions,
            unknown,
            raw_evidence: Vec::new(),
        })
    }

    async fn plan_effect(
        &self,
        _seat: &SeatHandle,
        question: &SeatQuestionCandidate,
        answer: &SeatAnswer,
    ) -> Result<Option<SeatEffectPlan>> {
        let Some(frame) = build_permission_response(question, answer) else {
            return Ok(None);
        };
        let summary = frame
            .get("result")
            .and_then(|r| r.get("outcome"))
            .map(ToString::to_string)
            .unwrap_or_else(|| "permission_response".into());
        Ok(Some(
            SeatEffectPlan::new(
                AnswerTransport::NativeRpc,
                serde_json::to_string(&frame)?,
                format!("ACP session/request_permission response ({summary})"),
            )
            .with_question_key(question.question_id.clone()),
        ))
    }

    async fn preflight(
        &self,
        _seat: &SeatHandle,
        question: &SeatQuestionCandidate,
        _plan: &SeatEffectPlan,
    ) -> Result<SeatPreflight> {
        if !self.inner.process.transport_live().await? {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::StateChanged,
                reason: "ACP child process is no longer live".into(),
            });
        }
        let st = self.inner.state.lock().await;
        if st.lifecycle.transport_closed {
            return Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::StateChanged,
                reason: "ACP stdout stream closed before permission response".into(),
            });
        }
        match st.question_states.get(&question.question_id) {
            Some(AcpPermissionState::Open) => Ok(SeatPreflight::Ready {
                detail: "ACP session/request_permission is still open".into(),
            }),
            Some(AcpPermissionState::Decided { outcome }) => Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::QuestionGone,
                reason: format!("ACP permission request already decided ({outcome})"),
            }),
            Some(AcpPermissionState::Cancelled { reason }) => Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::QuestionGone,
                reason: format!("ACP permission request was cancelled ({reason})"),
            }),
            None => Ok(SeatPreflight::Refused {
                kind: PreflightRefusalKind::QuestionGone,
                reason: "ACP permission request not found".into(),
            }),
        }
    }

    async fn execute_effect(
        &self,
        _seat: &SeatHandle,
        plan: &SeatEffectPlan,
        fence: &SeatWriteFence,
    ) -> Result<SeatResponse> {
        let frame: Value = serde_json::from_str(&plan.payload)?;
        if let Err(err) = self.inner.process.write_frame(&frame).await {
            if let Some(write_err) = err.downcast_ref::<ManagedWriteError>()
                && write_err.state == ManagedWriteState::NotSent
            {
                return Ok(SeatResponse {
                    adapter: SeatAdapterId::Acp,
                    transport: AnswerTransport::NativeRpc,
                    confirmation: AnswerConfirmation::NotSent {
                        reason: write_err.reason.clone(),
                    },
                    detail: Some(write_err.to_string()),
                });
            }
            return Err(err);
        }
        if let Some(question_id) = plan.question_key.clone() {
            let outcome = frame
                .get("result")
                .and_then(|r| r.get("outcome"))
                .map(ToString::to_string)
                .unwrap_or_default();
            self.inner
                .state
                .lock()
                .await
                .question_states
                .insert(question_id, AcpPermissionState::Decided { outcome });
        }
        Ok(SeatResponse {
            adapter: SeatAdapterId::Acp,
            transport: AnswerTransport::NativeRpc,
            confirmation: AnswerConfirmation::Unconfirmed,
            detail: Some(format!(
                "ACP permission response written to stdin (writer epoch {}); remote consumption not separately acknowledged",
                fence.lease_epoch
            )),
        })
    }

    async fn submit(
        &self,
        _seat: &SeatHandle,
        text: &str,
        fence: &SeatWriteFence,
    ) -> Result<SeatResponse> {
        let outcome = self.prompt(text, None).await?;
        let (confirmation, detail) = match outcome.status.as_str() {
            "accepted" => (
                AnswerConfirmation::Confirmed,
                Some(format!(
                    "ACP v{} session/prompt accepted (request_id={}, messageId={:?}, writer epoch {})",
                    outcome.protocol_version,
                    outcome.request_id,
                    outcome.message_id,
                    fence.lease_epoch
                )),
            ),
            "unknown" => (
                AnswerConfirmation::Unknown {
                    reason: outcome
                        .detail
                        .clone()
                        .unwrap_or_else(|| "ACP prompt acknowledgement uncertain".into()),
                },
                outcome.detail,
            ),
            _ => (AnswerConfirmation::Unconfirmed, outcome.detail),
        };
        Ok(SeatResponse {
            adapter: SeatAdapterId::Acp,
            transport: AnswerTransport::NativeRpc,
            confirmation,
            detail,
        })
    }

    async fn interrupt(&self, _seat: &SeatHandle, fence: &SeatWriteFence) -> Result<SeatResponse> {
        self.cancel().await?;
        Ok(SeatResponse {
            adapter: SeatAdapterId::Acp,
            transport: AnswerTransport::NativeRpc,
            confirmation: AnswerConfirmation::Unconfirmed,
            detail: Some(format!(
                "ACP session/cancel notification written (writer epoch {}); remote cancellation awaits state_update",
                fence.lease_epoch
            )),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v2_session_update_three_state_patch_upsert_chunks_and_background_lifecycle() {
        let mut st = State::default();
        st.lifecycle.initialized = true;
        st.lifecycle.negotiated_protocol_version = Some(2);
        st.lifecycle.foreground_state = "running".into();

        // 1. Streamed agent_message_chunk appends, then agent_message replaces or clears with null.
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "Hel"}}
            }}),
            &mut st,
        );
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message_chunk", "messageId": "m1", "content": {"type": "text", "text": "lo"}}
            }}),
            &mut st,
        );
        assert_eq!(st.messages["m1"].content[0]["text"], "Hello");

        // Omitted `content` leaves content unchanged while `_meta` patches top-level keys.
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message", "messageId": "m1", "_meta": {"k1": 1, "k2": 2}}
            }}),
            &mut st,
        );
        assert_eq!(st.messages["m1"].content[0]["text"], "Hello");
        assert_eq!(st.messages["m1"].meta.as_ref().and_then(|m| m.get("k1")), Some(&json!(1)));

        // Explicit `null` clears content and deletes `_meta.k1`.
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "agent_message", "messageId": "m1", "content": null, "_meta": {"k1": null}}
            }}),
            &mut st,
        );
        assert!(st.messages["m1"].content.is_empty());
        assert_eq!(st.messages["m1"].meta.as_ref().and_then(|m| m.get("k1")), None);
        assert_eq!(st.messages["m1"].meta.as_ref().and_then(|m| m.get("k2")), Some(&json!(2)));

        // 2. ToolCallUpdate 3-state patch + content chunk + plan replace/remove + unknown update tolerance.
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "tool_call_update", "toolCallId": "tc1", "name": "bash", "title": "Run tests", "kind": "execute", "status": "in_progress"}
            }}),
            &mut st,
        );
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "tool_call_update", "toolCallId": "tc1", "title": null, "status": "completed"}
            }}),
            &mut st,
        );
        assert_eq!(st.tool_calls["tc1"].name.as_deref(), Some("bash"));
        assert_eq!(st.tool_calls["tc1"].title, None);
        assert_eq!(st.tool_calls["tc1"].status, "completed");

        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "plan_update", "plan": {"planId": "p1", "type": "markdown", "content": "- step 1"}}
            }}),
            &mut st,
        );
        assert_eq!(st.plans.len(), 1);
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "_vendor_future_event", "foo": "bar"}
            }}),
            &mut st,
        );
        assert_eq!(st.lifecycle.unknown_updates.len(), 1);

        // 3. Idle with non-empty background work is NOT settled; repeated idle does NOT double-count;
        //    subsequent idle with explicit `background: []` IS settled; omitted `background` is unreported (`None`).
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": [{"id": "bg1"}]}
            }}),
            &mut st,
        );
        assert_eq!(st.lifecycle.completed_turns, 1);
        assert_eq!(st.lifecycle.background_active, Some(true));
        assert!(!st.lifecycle.session_settled);

        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn", "background": []}
            }}),
            &mut st,
        );
        assert_eq!(st.lifecycle.completed_turns, 1, "repeated idle snapshot must not double-count");
        assert_eq!(st.lifecycle.background_active, Some(false));
        assert!(st.lifecycle.session_settled);

        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                "sessionId": "s1",
                "update": {"sessionUpdate": "state_update", "state": "idle"}
            }}),
            &mut st,
        );
        assert_eq!(st.lifecycle.background_active, None);
        assert!(!st.lifecycle.session_settled);
    }

    #[test]
    fn permission_request_preserves_exact_rpc_id_and_refuses_silent_escalation() {
        let mut st = State::default();
        // Integer JSON-RPC id (like real omp --mode acp) + v2 command subject + only allow_always (no allow_once).
        ingest_frame(
            &json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "s1",
                    "title": "Run shell command",
                    "description": "Execute deployment script",
                    "subject": {"type": "command", "command": "rm -rf /tmp/x", "cwd": "/work"},
                    "options": [
                        {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                        {"optionId": "deny", "name": "Reject", "kind": "reject_once"}
                    ]
                }
            }),
            &mut st,
        );
        let q = st
            .questions
            .values()
            .next()
            .cloned()
            .expect("permission question");
        assert_eq!(q.question_kind, QuestionKind::ToolPermission);
        assert!(q.text.contains("Run shell command"));
        assert!(q.text.contains("rm -rf /tmp/x"));

        // `allow: true` MUST refuse (None) when no `allow_once` option exists (never escalate to `allow_always`).
        let escalated = build_permission_response(
            &q,
            &SeatAnswer {
                option_id: None,
                text: None,
                allow: Some(true),
                reason: "approve".into(),
            },
        );
        assert!(escalated.is_none(), "must never silently escalate to allow_always");

        // `allow: false` selects `reject_once` and echoes exact integer id `0`.
        let denied = build_permission_response(
            &q,
            &SeatAnswer {
                option_id: None,
                text: None,
                allow: Some(false),
                reason: "deny".into(),
            },
        )
        .expect("reject_once response");
        assert_eq!(denied["id"], json!(0));
        assert_eq!(denied["result"]["outcome"], json!({"outcome": "selected", "optionId": "deny"}));

        // Incoming $/cancel_request resolves the open question.
        ingest_frame(
            &json!({"jsonrpc": "2.0", "method": "$/cancel_request", "params": {"requestId": 0}}),
            &mut st,
        );
        assert!(matches!(
            st.question_states.get(&q.question_id),
            Some(AcpPermissionState::Cancelled { .. })
        ));
    }
}
