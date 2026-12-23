//! MCP alone owns these connections, workers, native definition and lifetime.
use std::{borrow::Cow, collections::BTreeMap, convert::Infallible, sync::Arc, time::Duration};
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_compat::{installation::UnitRef, recorded::{RecordedCall, Workers, joined, reconcile_original}};
use shenko_node::Node;
use shenko_store::Store;
use shenko_subject::{NativeChildService, NativeTaskHandlerPlugin};
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_types::{effect::*, evidence::ObservationLevel, ids::EntityId, operation::*,
    plugin_runtime::NativeCapabilityDeclaration, task::TaskRecord};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;
use crate::{McpConnection, UNIT_ID, protocol::{CANCELLED_BEFORE_DISPATCH, ENDED_BEFORE_DISPATCH, Response, Session}};

const NAME: &str = "compat.mcp.request";

/// Bytes of a failure reason kept in one receipt.
const REASON_BYTES: usize = 4096;

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Input {
    /// The exact installed connection.
    unit: UnitRef,
    /// One MCP request: {"method":"tools/list"} or {"method":"tools/call","params":{"name":"...","arguments":{...}}}.
    #[schemars(with = "RequestSchema")]
    request: Value,
    /// Seconds to wait for the response.
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 1, max = 600))]
    timeout_secs: u64,
}
fn default_timeout() -> u64 { 60 }

/// The published shape of `request`; its value is forwarded unchanged.
#[derive(schemars::JsonSchema)]
#[allow(dead_code)]
struct RequestSchema {
    method: String,
    #[serde(default)]
    params: serde_json::Map<String, Value>,
}

impl Input {
    /// Everything that can be checked before a connection is opened.
    fn checked(raw: &Value, node: &Node) -> Result<Self> {
        ensure!(serde_json::to_vec(raw)?.len() <= 64 * 1024, "MCP request exceeds 64 KiB");
        let input: Self = serde_json::from_value(raw.clone()).context("invalid compat.mcp.request input")?;
        ensure!((1..=600).contains(&input.timeout_secs), "timeout must be 1..=600 seconds");
        input.unit.installed(node, UNIT_ID)?;
        let _: rmcp::model::ClientRequest = serde_json::from_value(input.request.clone())
            .context("invalid MCP request; expected {method,params}")?;
        Ok(input)
    }
}

/// The input as it was judged: the parsed request, or the original of a refused one.
#[derive(Serialize)]
#[serde(untagged)]
enum Frozen<'a> { Checked(&'a Input), Refused(&'a Value) }

/// Why no response was observed. Only a dispatched request can have an
/// unknown outcome.
enum Failure { NotSent(anyhow::Error), Unsettled(anyhow::Error) }

fn reason(error: &anyhow::Error) -> String {
    let mut text = format!("{error:#}");
    if text.len() > REASON_BYTES {
        text.truncate(text.floor_char_boundary(REASON_BYTES));
        text.push('…');
    }
    text
}

type ConnectionKey = (String, String, String);
struct Connection { session: RwLock<Option<Session>>, stop: CancellationToken }

pub struct McpRuntime {
    store: Arc<Store>, node: Arc<Mutex<Node>>, workers: Workers,
    connections: Mutex<BTreeMap<ConnectionKey, Arc<Connection>>>,
}
impl Service for McpRuntime { const NAME: &'static str = "shenko.compat.mcp.runtime"; }

impl McpRuntime {
    async fn request(&self, input: &Input, task_id: EntityId, execution_stop: &CancellationToken)
        -> std::result::Result<(Value, Response), Failure> {
        let (connection, key) = self.connection(input).await.map_err(Failure::NotSent)?;
        let cancellation = connection.stop.child_token();
        let server;
        let result = {
            let slot = connection.session.read().await;
            let session = slot.as_ref().context("MCP connection was retired").map_err(Failure::NotSent)?;
            // Recheck a durable abort after the handshake: a cancellation
            // committed while Session::connect awaited negotiation must not
            // still dispatch tools/call once the read lease is held.
            server = session.server_info().map_err(Failure::NotSent)?;
            let abort = self.store.external_task(task_id).map_err(|error| Failure::NotSent(error.into()))?.abort_request;
            if abort.is_some() || connection.stop.is_cancelled() || execution_stop.is_cancelled() {
                return Ok((server, Response::Unknown { reason: CANCELLED_BEFORE_DISPATCH }));
            }
            let request = serde_json::from_value(input.request.clone()).map_err(|error| Failure::NotSent(error.into()))?;
            let request = session.request(request, Duration::from_secs(input.timeout_secs), &cancellation);
            tokio::pin!(request);
            loop {
                tokio::select! {
                    result = &mut request => break result,
                    _ = execution_stop.cancelled() => { cancellation.cancel(); break (&mut request).await; }
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {
                        match self.store.external_task(task_id) {
                            Ok(task) if task.abort_request.is_some() => cancellation.cancel(),
                            Ok(_) => {},
                            Err(error) => { cancellation.cancel(); let _ = (&mut request).await; break Err(error); }
                        }
                    }
                }
            }
        };
        if matches!(&result, Err(_) | Ok(Response::Unknown { .. })) {
            connection.stop.cancel();
            let mut slot = connection.session.write().await;
            let cleanup = if let Some(mut session) = slot.take() { session.close().await } else { Ok(()) };
            let mut connections = self.connections.lock();
            if connections.get(&key).is_some_and(|current| Arc::ptr_eq(current, &connection)) { connections.remove(&key); }
            match (result, cleanup) {
                // The process or socket is owned by this connection, not by the
                // request, so a request that never left keeps that outcome.
                (Ok(Response::Unknown { reason: ENDED_BEFORE_DISPATCH }), cleanup) => {
                    let error = anyhow::anyhow!("the MCP server connection had already ended; the next request opens a new one");
                    Err(Failure::NotSent(match cleanup {
                        Ok(()) => error,
                        Err(cleanup) => error.context(format!("MCP retirement also failed: {cleanup:#}")),
                    }))
                }
                (Err(error), Err(cleanup)) => Err(Failure::Unsettled(error.context(format!("MCP retirement also failed: {cleanup:#}")))),
                (Err(error), _) | (_, Err(error)) => Err(Failure::Unsettled(error)),
                (Ok(response), Ok(())) => Ok((server, response)),
            }
        } else { result.map(|response| (server, response)).map_err(Failure::Unsettled) }
    }

    /// The live session of one exact unit, opened when there is none.
    async fn connection(&self, input: &Input) -> Result<(Arc<Connection>, ConnectionKey)> {
        let (fact, bytes) = input.unit.installed(&self.node.lock(), UNIT_ID)?;
        ensure!(fact.descriptor.config["compat"]["format"] == "mcp-connection", "unit is not an MCP connection");
        let profile: McpConnection = serde_json::from_slice(&bytes)?;
        let key = (input.unit.unit_id.clone(), input.unit.revision.clone(), input.unit.artifact_digest.0.clone());
        let connection = self.connections.lock().entry(key.clone()).or_insert_with(|| Arc::new(Connection {
            session: RwLock::new(None), stop: self.workers.stop.child_token(),
        })).clone();
        // Single-flight opening per profile; established requests share a read
        // lease and can run concurrently in the same real MCP session.
        if connection.session.read().await.is_none() {
            let mut slot = connection.session.write().await;
            if slot.is_none() {
                ensure!(!connection.stop.is_cancelled(), "MCP connection is retiring");
                *slot = Some(Session::connect(&profile.connection, Duration::from_secs(input.timeout_secs.min(30))).await?);
            }
        }
        Ok((connection, key))
    }

    async fn run(self: Arc<Self>, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        ensure!(invocation.task.kind == NAME && invocation.task.definition_version == 1, "MCP task identity mismatch");
        let raw = std::mem::take(&mut invocation.input);
        let checked = Input::checked(&raw, &self.node.lock());
        let (frozen, source) = match &checked {
            Ok(input) => (Frozen::Checked(input), serde_json::to_value(&input.unit)?),
            Err(_) => (Frozen::Refused(&raw), raw["unit"].clone()),
        };
        let mut call = RecordedCall::prepare(&self.store, &invocation, &descriptor()?, &frozen, source.clone(),
            "observed MCP response or explicit unknown; isError remains failure; no claim of remote business success",
            "an armed MCP request is never automatically repeated, including after controller replacement")?;
        if let Some(existing) = call.arm(&self.store, &invocation)? { return Ok(existing); }
        if self.workers.stop.is_cancelled() || invocation.cancellation.is_cancelled() || self.store.external_task(invocation.task.task_id)?.abort_request.is_some() {
            return call.observe(&self.store, json!({"source":source,"status":"cancelled_before_dispatch"}),
                Some(OperationOutcome::Cancelled), EffectStatus::None, None);
        }
        let input = match checked {
            Ok(input) => input,
            Err(error) => return call.observe(&self.store, json!({"source":source,"protocol":{"status":"not_sent",
                "request_sent":false,"reason":reason(&error)}}), Some(OperationOutcome::Failed), EffectStatus::None, None),
        };
        let (value, outcome, level) = match self.request(&input, invocation.task.task_id, &invocation.cancellation).await {
            Ok((server, Response::Received { result })) => {
                let outcome = if result.get("isError").and_then(Value::as_bool) == Some(true) { OperationOutcome::Failed } else { OperationOutcome::Succeeded };
                (json!({"status":"received","result":result,"server":server}), Some(outcome), Some(ObservationLevel::RemoteCompleted))
            }
            Ok((server, Response::Rejected { error })) => (json!({"status":"rejected","error":error,"server":server}), Some(OperationOutcome::Failed), Some(ObservationLevel::RemoteCompleted)),
            Ok((server, Response::Unknown { reason: CANCELLED_BEFORE_DISPATCH })) => (json!({"status":"cancelled_before_dispatch","server":server}), Some(OperationOutcome::Cancelled), None),
            Ok((server, Response::Unknown { reason })) => (json!({"status":"unknown","reason":reason,"server":server}), None, None),
            Err(Failure::NotSent(error)) => (json!({"status":"not_sent","request_sent":false,"reason":reason(&error)}), Some(OperationOutcome::Failed), None),
            Err(Failure::Unsettled(error)) => (json!({"status":"unknown","reason":reason(&error)}), None, None),
        };
        // This operation owns the request/response exchange, not the remote
        // business goal. A response completes that exchange even if isError
        // reports failure or the result describes an ongoing server task.
        // Absence of a response never becomes a completed exchange, and a
        // request that was not sent has no exchange at all.
        let effect = match outcome {
            Some(OperationOutcome::Cancelled) => EffectStatus::None,
            Some(_) if value["request_sent"] == false => EffectStatus::None,
            Some(_) => EffectStatus::Complete,
            None => EffectStatus::Unknown,
        };
        call.observe(&self.store, json!({"source":source,"protocol":value,
            "effect_scope":"protocol_exchange","remote_business_success_proven":false,
            "remote_business_effect_status":"not_independently_verified"}), outcome, effect, level)
    }

    /// Reconcile idle as well as active connections against Node authority.
    /// Read failure retires the affected connection instead of keeping it live.
    /// Node contention decides nothing: the connection stays until a read
    /// on a later tick succeeds.
    pub async fn reconcile_connections(&self) -> Result<()> {
        let mut error = None;
        let mut retired = Vec::new();
        {
            let node = self.node.lock();
            self.connections.lock().retain(|(id, revision, digest), connection| {
                let keep = match node.current_unit_selection(id) {
                    Ok(Some(current)) => current.enabled && current.revision == *revision && current.artifact_digest.0 == *digest,
                    Ok(None) => false,
                    Err(failure) if shenko_node::node_contention(&failure) => {
                        tracing::warn!(unit_id = %id, error = %format!("{failure:#}"),
                            "MCP connection reconciliation met Node contention; keeping the connection");
                        true
                    }
                    Err(failure) => { if error.is_none() { error = Some(failure); } false },
                };
                if !keep { connection.stop.cancel(); retired.push(connection.clone()); }
                keep
            });
        }
        for connection in retired {
            if let Some(mut session) = connection.session.write().await.take() {
                if let Err(failure) = session.close().await { if error.is_none() { error = Some(failure); } }
            }
        }
        match error { Some(error) => Err(error), None => Ok(()) }
    }

    async fn retire(&self) -> Result<()> {
        self.workers.close().await;
        let connections = std::mem::take(&mut *self.connections.lock());
        let mut errors = Vec::new();
        for connection in connections.into_values() {
            connection.stop.cancel();
            if let Some(mut session) = connection.session.write().await.take() {
                if let Err(error) = session.close().await { errors.push(error.to_string()); }
            }
        }
        ensure!(errors.is_empty(), "MCP retirement failed: {}", errors.join("; "));
        Ok(())
    }
}

const PROMPT: &str = "Optional MCP adapter, not a bundled external service. Input {\"unit\":{\"unit_id\":\"...\",\"revision\":\"...\",\"artifact_digest\":\"...\"},\"request\":{\"method\":\"...\",\"params\":{...}},\"timeout_secs\"?:1..600}. Copy unit unchanged from the connected units listed in the child's tool catalog. {\"method\":\"tools/list\"} returns the server's tools and their arguments; {\"method\":\"tools/call\",\"params\":{\"name\":\"...\",\"arguments\":{...}}} runs one. One request on the exact installed connection; pagination and follow-ups are explicit. Status not_sent means that the request never reached the server and gives the reason; status unknown means that the server may have acted. Results retain server metadata. A receipt's learning_source can support a separate, correctable cognition unit; it does not authorize adoption or global rules.";

fn descriptor() -> anyhow::Result<NativeTaskDescriptor> {
    Ok(NativeTaskDescriptor { kind: NAME.into(), definition_version: 1,
        implementation_ref: shenko_types::task::ImplementationRef {
            plugin_id: "485e5654-274e-490b-939a-ab1255864246".parse().expect("fixed MCP plugin identity"),
            artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?, registry_revision: 0 },
        role_revision: "native-child/1".into(), authority_refs: vec!["compat.mcp/v1".into()],
        prompt_section: Some(PROMPT.into()) })
}

/// The text that lists the connected units stays below this size.
const CONNECTED_UNITS_BYTES: usize = 2048;

/// The enabled connections with the exact `unit` value of each.
fn connected_units(node: &Node) -> Result<String> {
    let mut units = node.installed_unit_facts()?.into_iter()
        .filter(|fact| fact.enabled && fact.descriptor.config["compat"]["format"] == "mcp-connection")
        .collect::<Vec<_>>();
    if units.is_empty() {
        return Ok("Connected units: none is enabled, so no request can succeed.".into());
    }
    units.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
    let mut text = String::from("Connected units:");
    let total = units.len();
    for (index, fact) in units.into_iter().enumerate() {
        let card = fact.descriptor.config["cognition"]["capability_card"].as_str().unwrap_or_default();
        let card = card.split_whitespace().collect::<Vec<_>>().join(" ");
        let short = &card[..card.floor_char_boundary(200)];
        let unit = UnitRef { unit_id: fact.unit_id, revision: fact.revision, artifact_digest: fact.artifact_digest };
        let line = format!("\n- {short}{} \"unit\":{}", if short.len() < card.len() { "…" } else { "" }, serde_json::to_string(&unit)?);
        if text.len() + line.len() > CONNECTED_UNITS_BYTES - 64 {
            text.push_str(&format!("\n- {} more; cognition.unit.list names them", total - index));
            break;
        }
        text.push_str(&line);
    }
    Ok(text)
}

struct Handler(Arc<McpRuntime>);
#[async_trait]
impl NativeTaskHandler for Handler {
    fn purpose(&self) -> Option<&'static str> { Some("外部 MCP 服务，如网页搜索") }
    fn joins_execution_on_cancel(&self) -> bool { true }
    fn input_schema(&self) -> Value { shenko_types::tool::parameters_for::<Input>() }
    fn installed_facts(&self) -> Option<String> {
        Some(connected_units(&self.0.node.lock())
            .unwrap_or_else(|error| format!("Connected units could not be read: {error:#}")))
    }
    fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> { descriptor() }
    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration { capability_id: NAME.into(), version: "1".into(), description: PROMPT.into(),
            usage: Some("child tool [tool:compat.mcp.request:1] {\"unit\":{\"unit_id\":\"...\",\"revision\":\"...\",\"artifact_digest\":\"blake3:...\"},\"request\":{\"method\":\"tools/list\",\"params\":{}}}".into()) }]
    }
    fn effect_contracts(&self) -> anyhow::Result<Vec<EffectContract>> {
        let descriptor = descriptor()?;
        Ok(vec![EffectContractBuilder::new(descriptor.implementation_ref.plugin_id, descriptor.implementation(), NAME, 1)
            .resource("external_mcp_service", "exact_installed_profile", ResourceAccess::Execute)
            .action(EffectActionKind::Cancel).idempotency(IdempotencyGuarantee::None)
            .external_effect(ExternalEffect { kind: "mcp_protocol_request".into(), description: "May start an explicitly configured stdio server and invoke external capabilities; tool annotations are not effect guarantees".into(), reversible: false, compensation_possible: false })
            .cancel(CancelContract { can_cancel_before_start: true, can_cancel_in_flight: true, cancel_confirms_stopped: false, may_have_partial_effect: true })
            .checkpoint(CheckpointContract { capturable: vec!["frozen profile identity and observed protocol receipts".into()], excluded: vec!["remote effects and live process/session state".into()], coordinated: false, consistency: "local ledger only".into() })
            .lifecycle(LifecycleContract { on_upgrade: "retire old connections; never replay armed requests".into(), on_uninstall: "withdraw native definition, cancel and join owned workers and sessions; remote effects may remain".into(), on_crash: "reconcile original receipts; unknown remains unknown".into(), receipt_readable_after_removal: true })
            .basis(GuaranteeBasis::ClaimOnly).build()])
    }
    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        joined(self.0.workers.spawn(self.0.clone().run(invocation))?).await
    }
    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        reconcile_original(&self.0.store, task, operation_id, NAME)
    }
}

pub struct McpPlugin;
impl Plugin for McpPlugin {
    type Config = shenko_compat::runtime::AdapterHost;
    type Input = Self::Config;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;
    fn name(&self) -> Cow<'_, str> { Cow::Borrowed("shenko-compat-mcp") }
    fn inject(&self) -> InjectSpec { InjectSpec::none().require(NativeChildService::NAME) }
    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> { Ok(config) }
    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let generation = McpGeneration { shared_artifact_reader: config.shared_artifact_reader };
        shenko_compat::runtime::watch_installed(ctx, config.clone(), UNIT_ID, generation, |ctx| async move {
            ctx.try_service::<McpRuntime>()?.reconcile_connections().await
        }).await.map_err(std::io::Error::other)
    }
}

#[derive(Clone)]
struct McpGeneration {
    shared_artifact_reader: bool,
}
impl Plugin for McpGeneration {
    type Config = (Arc<Store>, Arc<Mutex<Node>>);
    type Input = Self::Config;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;
    fn name(&self) -> Cow<'_, str> { Cow::Borrowed("shenko-compat-mcp-generation") }
    fn inject(&self) -> InjectSpec { InjectSpec::none().require(NativeChildService::NAME) }
    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> { Ok(config) }
    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let runtime = Arc::new(McpRuntime { store: config.0.clone(), node: config.1.clone(), workers: Workers::default(), connections: Mutex::new(BTreeMap::new()) });
        let cleanup = runtime.clone();
        // Native fallible cleanup retains failure at Cordis's disposal
        // boundary. Logging and returning () would attest false success.
        ctx.effect(move || async move {
            cleanup.retire().await.map_err(std::io::Error::other)
        })
        .map_err(std::io::Error::other)?;
        let _published = ctx.provide(runtime.clone()).map_err(std::io::Error::other)?;
        let handler: Arc<dyn NativeTaskHandler> = Arc::new(Handler(runtime));
        NativeTaskHandlerPlugin.apply(ctx.clone(), &handler).await?;
        if !self.shared_artifact_reader {
            install_artifact_reader(ctx.clone(), config.0.clone()).await?;
        }
        install_usage_digest(ctx, config.0.clone()).await
    }
}

/// Publishes the shared bounded CAS reader alongside the MCP definition so a
/// `learning_source` digest is actually retrievable while this plugin runs.
pub(crate) async fn install_artifact_reader(ctx: Context, store: Arc<Store>) -> Result<(), std::io::Error> {
    shenko_compat::artifact::ArtifactReadPlugin.apply(ctx, &store).await
}

/// Publishes the bounded observation digest with the same generation so MCP
/// usage evidence can be summarized while this plugin runs.
pub(crate) async fn install_usage_digest(ctx: Context, store: Arc<Store>) -> Result<(), std::io::Error> {
    shenko_compat::usage::UsageDigestPlugin.apply(ctx, &store).await
}
