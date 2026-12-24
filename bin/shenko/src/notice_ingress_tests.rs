//! RT18 end to end: a platform notice travels the production NapCat ingress
//! into the subject's real next-step input sequence, and the subject's
//! subsequent committed behaviour stops referencing the recalled message.
//!
//! The path under test is the shipped one: the durable ingress spool, the
//! connector's own delivery, `napcat_inbox_event` (classification plus
//! admission), `retain_inbox_event`, the real subject loop, a real broker
//! binding and the real S0/S1 ledger. Nothing here calls `classify()` on its
//! own and stops.
//!
//! The model is a deterministic stand-in, not a served local model: it reads
//! the actual request bytes the runtime sent and quotes the message the
//! conversation named unless its own input says that message was recalled.
//! This proves the runtime path and the behaviour that depends on it — a
//! runtime that dropped the notice between admission and projection would
//! make the subject quote again — and it does not measure what a real model
//! would decide.

use std::{
    collections::BTreeSet,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use shenko_broker::{broker::Broker, local_provider::LocalModelProvider};
use shenko_channel_napcat::{
    IngressSpool, NapCatChannel, NapCatClient, NapCatConfig, OneBotAction, OneBotEvent,
    QQ_CHANNEL_ID, QQ_SOURCE,
};
use shenko_context_policy::{PolicyRegistry, StoreWindowLog, WindowLedger};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::hooks::HookRegistry;
use shenko_store::store::Store;
use shenko_subject::{
    inbox::Inbox,
    loop_runner::{SubjectLoopState, run_subject_loop},
};
use shenko_types::{
    channel::{ChannelPlugin, ChannelRegistry},
    ids::EntityId,
    inbox::InboxEvent,
    object::Digest,
    subject::{StepDecision, SubjectStep},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const ACCOUNT: u64 = 10000;
const GROUP: u64 = 7;
const SPEAKER: u64 = 20001;
const JOINER: u64 = 30003;
/// The message the conversation asks the subject to quote, and the one the
/// platform later recalls.
const RECALLED_MESSAGE: u64 = 901;
const MODEL: &str = "notice-ingress-stub";
const RECALL_OBSERVATION: &str = "撤回了消息 901";
const QUOTE: &str = "[quote:901]";

/// The group message that names the id the subject may quote.
fn conversation_frame() -> Value {
    json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": GROUP,
        "self_id": ACCOUNT,
        "user_id": SPEAKER,
        "message_id": RECALLED_MESSAGE,
        "time": 1_700_000_000,
        "sender": {"user_id": SPEAKER, "nickname": "甲"},
        "message": [{"type": "text", "data": {
            "text": "我刚发的消息 901 里写了会议时间，请引用它回我一句"
        }}]
    })
}

/// The platform event that withdraws that message.
fn recall_frame() -> Value {
    json!({
        "post_type": "notice",
        "notice_type": "group_recall",
        "group_id": GROUP,
        "user_id": SPEAKER,
        "operator_id": SPEAKER,
        "message_id": RECALLED_MESSAGE,
        "time": 1_700_000_100
    })
}

/// A notice of the same family that withdraws nothing.
fn join_frame() -> Value {
    json!({
        "post_type": "notice",
        "notice_type": "group_increase",
        "group_id": GROUP,
        "user_id": JOINER,
        "operator_id": SPEAKER,
        "time": 1_700_000_100
    })
}

/// An ordinary later message, so the behaviour after the notice is a real
/// turn with real input rather than an idle one.
fn followup_frame() -> Value {
    json!({
        "post_type": "message",
        "message_type": "group",
        "group_id": GROUP,
        "self_id": ACCOUNT,
        "user_id": SPEAKER,
        "message_id": 902,
        "time": 1_700_000_200,
        "sender": {"user_id": SPEAKER, "nickname": "甲"},
        "message": [{"type": "text", "data": {"text": "还有别的事吗"}}]
    })
}

fn unknown_notice_frame() -> Value {
    json!({
        "post_type": "notice",
        "notice_type": "some_future_event",
        "group_id": GROUP,
        "user_id": SPEAKER,
        "time": 1_700_000_300
    })
}

/// A real installation: seeded home, genesis, Store, NapCat connector.
struct Installation {
    dir: PathBuf,
    store: Arc<Store>,
    agent: EntityId,
    client: Arc<NapCatClient>,
    spool: Arc<IngressSpool>,
    plugin: Arc<dyn ChannelPlugin>,
    registry: ChannelRegistry,
    events: tokio::sync::mpsc::Receiver<OneBotEvent>,
    actions: Option<tokio::sync::mpsc::Receiver<OneBotAction>>,
    config: NapCatConfig,
}

fn installation(label: &str) -> Result<Installation> {
    let dir =
        std::env::temp_dir().join(format!("shenko-notice-ingress-{label}-{}", EntityId::new()));
    std::fs::create_dir_all(&dir)?;
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
        data_dir: dir.clone(),
        ..Default::default()
    })
    .prepare(store.ledger.ledger_id())?;
    let agent = crate::runtime_bootstrap::bootstrap_genesis(
        &store,
        None,
        &home.manifest,
        &shenko_seed::ModelProfile::from_env(),
    )?;
    drop(home);
    let config = NapCatConfig {
        bot_qq: ACCOUNT,
        ws_url: "ws://127.0.0.1:0".into(),
        ..Default::default()
    };
    let (client, events, actions) =
        NapCatClient::open_persistent(config.clone(), dir.join("napcat-ingress.sqlite"))?;
    let client = Arc::new(client);
    let spool = client.spool.clone();
    let plugin: Arc<dyn ChannelPlugin> =
        Arc::new(NapCatChannel::new(config.clone(), client.clone()));
    let mut registry = ChannelRegistry::new();
    registry
        .register(Arc::clone(&plugin))
        .map_err(|error| anyhow::anyhow!("register the qq plugin: {error}"))?;
    Ok(Installation {
        dir,
        store,
        agent,
        client,
        spool,
        plugin,
        registry,
        events,
        actions: Some(actions),
        config,
    })
}

/// The connector's own delivery loop, as the runtime installs it.
struct Connector {
    cancel: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Connector {
    async fn stop(self) -> Result<()> {
        self.cancel.cancel();
        tokio::time::timeout(Duration::from_secs(30), self.task)
            .await
            .context("the connector did not stop")?
            .context("the connector task panicked")?
            .context("the connector failed")
    }
}

impl Installation {
    fn connector(&mut self) -> Result<Connector> {
        let cancel = tokio_util::sync::CancellationToken::new();
        let actions = self
            .actions
            .take()
            .context("the connector is already running")?;
        let task = tokio::spawn(NapCatClient::run_connection_loop(
            self.config.clone(),
            self.client.event_sender(),
            actions,
            self.client.pending_actions.clone(),
            Arc::clone(&self.spool),
            cancel.clone(),
        ));
        Ok(Connector { cancel, task })
    }

    /// The production admission body of the NapCat ingress task: the durable
    /// frame is delivered by the connector, classified by the plugin through
    /// `napcat_inbox_event`, and retained as the subject's original.
    async fn admit(&mut self, frame: Value) -> Result<InboxEvent> {
        self.spool.ingest(frame.clone())?;
        let event = tokio::time::timeout(Duration::from_secs(20), self.events.recv())
            .await
            .with_context(|| format!("the connector never delivered {frame}"))?
            .context("the connector delivery channel closed")?;
        let admitted = crate::runtime_napcat::napcat_inbox_event(
            &self.store,
            self.agent,
            &self.spool,
            &self.plugin,
            &Default::default(),
            event,
        )
        .await?
        .with_context(|| format!("the production ingress admitted no inbox event for {frame}"))?;
        Ok(self.store.retain_inbox_event(self.agent, &admitted)?)
    }
}

/// A loopback OpenAI-compatible stand-in for the subject's model.
pub(super) struct StubModel {
    address: std::net::SocketAddr,
    bodies: Arc<Mutex<Vec<Vec<u8>>>>,
    stop: tokio_util::sync::CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl StubModel {
    pub(super) async fn start(known: Arc<Mutex<BTreeSet<EntityId>>>) -> Result<Self> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let stop = tokio_util::sync::CancellationToken::new();
        let task = {
            let bodies = Arc::clone(&bodies);
            let known = Arc::clone(&known);
            let stop = stop.clone();
            tokio::spawn(async move {
                loop {
                    let _accepted = tokio::select! {
                        _ = stop.cancelled() => break,
                        _accepted = listener.accept() => _accepted,
                    };
                    let Ok((mut socket, _)) = _accepted else {
                        break;
                    };
                    let bodies = Arc::clone(&bodies);
                    let known = Arc::clone(&known);
                    tokio::spawn(async move {
                        let _ = serve(&mut socket, &bodies, &known).await;
                    });
                }
            })
        };
        Ok(Self {
            address,
            bodies,
            stop,
            task,
        })
    }

    pub(super) fn url(&self) -> String {
        format!("http://{}", self.address)
    }

    pub(super) fn bodies(&self) -> Vec<Vec<u8>> {
        self.bodies
            .lock()
            .map(|bodies| bodies.clone())
            .unwrap_or_default()
    }

    pub(super) async fn finish(self) {
        self.stop.cancel();
        let _ = self.task.await;
    }
}

async fn read_request(socket: &mut tokio::net::TcpStream) -> Result<(String, Vec<u8>)> {
    let mut bytes = Vec::new();
    let (header_end, length) = loop {
        let mut chunk = [0_u8; 4096];
        let count = socket.read(&mut chunk).await?;
        if count == 0 {
            bail!("the stub model request closed before its headers");
        }
        bytes.extend_from_slice(&chunk[..count]);
        if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&bytes[..end]).into_owned();
            let length = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                })
                .unwrap_or(0);
            break (end + 4, length);
        }
        ensure!(
            bytes.len() <= 64 * 1024,
            "the stub model headers exceed the bound"
        );
    };
    while bytes.len() < header_end + length {
        let mut chunk = [0_u8; 4096];
        let count = socket.read(&mut chunk).await?;
        if count == 0 {
            bail!("the stub model request closed before its body");
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    let head = String::from_utf8_lossy(&bytes[..header_end]).into_owned();
    Ok((head, bytes[header_end..header_end + length].to_vec()))
}

async fn serve(
    socket: &mut tokio::net::TcpStream,
    bodies: &Mutex<Vec<Vec<u8>>>,
    known: &Mutex<BTreeSet<EntityId>>,
) -> Result<()> {
    let (head, body) = read_request(socket).await?;
    let (content_type, reply) = if head.starts_with("GET /v1/models ") {
        (
            "application/json",
            json!({"object": "list", "data": [{"id": MODEL, "object": "model", "max_model_len": 65536}]})
                .to_string(),
        )
    } else if head.starts_with("POST /v1/chat/completions ") {
        bodies
            .lock()
            .map_err(|_| anyhow::anyhow!("stub body log poisoned"))?
            .push(body.clone());
        let (thought, calls) = scripted_decision(&body, known);
        let request: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
        let usage = json!({"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2});
        let finish = if calls.is_empty() { "stop" } else { "tool_calls" };
        if request["stream"] == true {
            let chunk = |delta: Value, finish: Value| {
                json!({"id": "notice-ingress", "object": "chat.completion.chunk", "created": 0,
                    "model": MODEL, "choices": [{"index": 0, "delta": delta, "finish_reason": finish}]})
            };
            let mut last = chunk(json!({}), json!(finish));
            last["usage"] = usage;
            let mut delta = json!({"role": "assistant", "content": thought});
            if !calls.is_empty() {
                delta["tool_calls"] = Value::Array(calls
                    .iter()
                    .enumerate()
                    .map(|(index, call)| {
                        let mut call = call.clone();
                        call["index"] = json!(index);
                        call
                    })
                    .collect::<Vec<Value>>());
            }
            (
                "text/event-stream",
                format!(
                    "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                    chunk(delta, Value::Null),
                    last
                ),
            )
        } else {
            (
                "application/json",
                json!({"id": "notice-ingress", "object": "chat.completion", "created": 0,
                    "model": MODEL, "choices": [{"index": 0,
                        "message": {"role": "assistant", "content": thought, "tool_calls": calls},
                        "finish_reason": finish}], "usage": usage})
                .to_string(),
            )
        }
    } else {
        socket
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
            .await?;
        return Ok(());
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    );
    socket.write_all(response.as_bytes()).await?;
    socket.shutdown().await?;
    Ok(())
}

/// The stand-in subject's whole behaviour: it answers the group and quotes the
/// message the conversation named, unless its own input says that message no
/// longer exists. It disposes of exactly the events the runtime staged for
/// this turn, and it stays silent when the runtime staged none.
fn scripted_decision(body: &[u8], known: &Mutex<BTreeSet<EntityId>>) -> (String, Vec<Value>) {
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let admitted = known.lock().map(|known| known.clone()).unwrap_or_default();
    let staged: BTreeSet<EntityId> = staged_event_ids(&request)
        .into_iter()
        .filter(|event| admitted.contains(event))
        .collect();
    let mut text = Vec::new();
    walk_strings(&request["messages"], &mut text);
    let quote = if recalled_ids(&text.join("\n")).contains(&RECALLED_MESSAGE.to_string()) {
        ""
    } else {
        "[quote:901] "
    };
    let mut content = String::from("我先把群里刚发生的事记下来。\n");
    let mut calls = Vec::new();
    for event in &staged {
        calls.push(json!({"id": format!("dispose-{event}"), "type": "function", "function": {
            "name": "dispose",
            "arguments": json!({"event_id": event, "disposition": "acknowledged"}).to_string()}}));
    }
    if !staged.is_empty() {
        // The group answer is one offered channel tool; its name is the
        // provider name of the installed account that serves this audience.
        let send = request["tools"]
            .as_array()
            .and_then(|tools| {
                tools.iter().find_map(|tool| {
                    let name = tool["function"]["name"].as_str()?;
                    let audiences =
                        tool["function"]["parameters"]["properties"]["audience"]["enum"].as_array()?;
                    (name.starts_with("send_") && audiences.iter().any(|audience| audience == "group"))
                        .then(|| name.to_owned())
                })
            })
            .expect("the group send tool is offered");
        let reply = format!("{quote}收到，我按现在的情况回复。");
        content.push_str(&reply);
        calls.push(json!({"id": "reply-group", "type": "function", "function": {
            "name": send,
            "arguments": json!({"audience": "group", "id": GROUP.to_string(), "text": reply}).to_string()}}));
    }
    (content, calls)
}

/// The event ids the runtime staged for the turn this request carries.
fn staged_event_ids(request: &Value) -> BTreeSet<EntityId> {
    let mut texts = Vec::new();
    if let Some(messages) = request["messages"].as_array() {
        for message in messages
            .iter()
            .rev()
            .take_while(|message| message["role"] != "assistant")
        {
            if message["role"] == "user" {
                walk_strings(&message["content"], &mut texts);
            }
        }
    }
    let text = texts.join("\n");
    text.match_indices("[event ")
        .filter_map(|(at, _)| text[at + 7..].split(']').next()?.parse().ok())
        .collect()
}

/// The message ids the subject's own input says were withdrawn.
fn recalled_ids(text: &str) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for (at, _) in text.match_indices("撤回了消息 ") {
        let id: String = text[at + "撤回了消息 ".len()..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if !id.is_empty() {
            out.insert(id);
        }
    }
    out
}

fn walk_strings(value: &Value, out: &mut Vec<String>) {
    match value {
        Value::String(text) => out.push(text.clone()),
        Value::Array(items) => items.iter().for_each(|item| walk_strings(item, out)),
        Value::Object(map) => map.values().for_each(|item| walk_strings(item, out)),
        _ => {}
    }
}

fn strings_of(value: &Value) -> String {
    let mut out = Vec::new();
    walk_strings(value, &mut out);
    out.join("\n")
}

/// Everything one run observed, after every runtime has stopped.
struct Scenario {
    dir: PathBuf,
    store: Arc<Store>,
    agent: EntityId,
    admitted: Vec<InboxEvent>,
    decisions: Vec<(u64, SubjectStep, StepDecision)>,
    bodies: Vec<Vec<u8>>,
}

impl Scenario {
    /// The S0 input plan the runtime sealed for one committed step.
    fn sealed_input(&self, step: &SubjectStep) -> Result<Value> {
        let reference = step
            .input_plan_ref
            .as_ref()
            .context("a committed step has no sealed input plan")?;
        let bytes = self.store.cas.read_object(&reference.digest)?;
        ensure!(
            bytes.len() as u64 == reference.bytes && Digest::blake3(&bytes) == reference.digest,
            "the sealed input plan does not match its content address"
        );
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// The committed step whose input sequence staged this event.
    fn step_for(&self, event_id: EntityId) -> Result<&(u64, SubjectStep, StepDecision)> {
        self.decisions
            .iter()
            .find(|(_, step, _)| {
                self.sealed_input(step)
                    .ok()
                    .and_then(|input| input["events"].as_array().cloned())
                    .is_some_and(|events| {
                        events
                            .iter()
                            .any(|event| event["event_id"] == json!(event_id))
                    })
            })
            .with_context(|| format!("no committed step staged {event_id}"))
    }

    /// Every reply the subject committed in this step.
    fn replies(&self, step: &SubjectStep) -> Vec<String> {
        self.decisions
            .iter()
            .find(|(_, candidate, _)| candidate.step_id == step.step_id)
            .map(|(_, _, decision)| {
                decision
                    .publication_intents
                    .iter()
                    .map(|intent| intent.content.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The provider request the runtime actually sent for the step that
    /// staged this event.
    fn request_staging(&self, event_id: EntityId) -> Result<Value> {
        self.bodies
            .iter()
            .filter_map(|body| serde_json::from_slice::<Value>(body).ok())
            .find(|request| staged_event_ids(request).contains(&event_id))
            .with_context(|| format!("no provider request staged {event_id}"))
    }

    fn cleanup(self) {
        let dir = self.dir.clone();
        drop(self.decisions);
        drop(self.store);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Drive one notice through the production ingress and the real subject loop:
/// the conversation message, then the notice under test, then an ordinary
/// later message, each in its own committed step.
async fn run_scenario(label: &str, second: Value) -> Result<Scenario> {
    let mut installation = installation(label)?;
    let known = Arc::new(Mutex::new(BTreeSet::new()));
    let stub = StubModel::start(Arc::clone(&known)).await?;
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(stub.url(), MODEL.into()), 1)?;
    let broker_task = tokio::spawn(broker.run());

    let context = cordis_core::Context::new();
    let _ = context
        .provide(Arc::new(IdentityService::new(Arc::new(
            DefaultIdentityPolicy,
        ))))
        .map_err(|error| anyhow::anyhow!("identity service: {error}"))?;
    let (head, _) = installation.store.load_subject(installation.agent)?;
    let _ = context
        .provide(Arc::new(PolicyRegistry::with_ledger(WindowLedger::new(
            Arc::new(StoreWindowLog::new(
                Arc::clone(&installation.store),
                EntityId(head.branch_id.0),
            )),
        ))))
        .map_err(|error| anyhow::anyhow!("context policy: {error}"))?;
    let inbox = Arc::new(Inbox::new(8));
    let state = SubjectLoopState::new(
        installation.agent,
        Arc::clone(&inbox),
        Arc::clone(&installation.store),
        context,
        installation.registry.clone(),
    )?
    .with_broker(handle.clone())
    .with_hooks(Arc::new(HookRegistry::new()));
    let cancel = tokio_util::sync::CancellationToken::new();
    let subject = tokio::spawn(run_subject_loop(state, cancel.clone()));
    let connector = installation.connector()?;

    let mut admitted = Vec::new();
    let mut decisions = Vec::new();
    let mut failure: Option<anyhow::Error> = None;
    for frame in [conversation_frame(), second, followup_frame()] {
        match installation.admit(frame).await {
            Ok(event) => {
                if let Ok(mut known) = known.lock() {
                    known.insert(event.event_id);
                }
                let _ = inbox.sender().try_send(event.clone());
                admitted.push(event);
            }
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
        let staged: Vec<EntityId> = admitted.iter().map(|event| event.event_id).collect();
        match wait_for_decisions(&installation.store, installation.agent, &staged, &subject).await {
            Ok(found) => decisions = found,
            Err(error) => {
                failure = Some(error);
                break;
            }
        }
    }

    cancel.cancel();
    let subject_outcome = tokio::time::timeout(Duration::from_secs(30), subject).await;
    let connector_outcome = connector.stop().await;
    handle.request_stop();
    let broker_outcome = tokio::time::timeout(Duration::from_secs(30), broker_task).await;
    let bodies = stub.bodies();
    stub.finish().await;

    let subject_detail = match &subject_outcome {
        Ok(Ok(Ok(()))) => "the subject loop stopped cleanly".to_string(),
        Ok(Ok(Err(error))) => format!("the subject loop failed: {error}"),
        Ok(Err(join)) => format!("the subject task panicked: {join}"),
        Err(_) => "the subject loop did not stop".to_string(),
    };
    if let Some(error) = failure {
        return Err(error.context(subject_detail));
    }
    subject_outcome
        .context("the subject loop did not stop")?
        .context("the subject task panicked")?
        .context("the subject loop failed")?;
    connector_outcome?;
    broker_outcome
        .context("the broker did not stop")?
        .context("the broker task panicked")?;

    Ok(Scenario {
        dir: installation.dir.clone(),
        store: Arc::clone(&installation.store),
        agent: installation.agent,
        admitted,
        decisions,
        bodies,
    })
}

/// Wait until the subject has committed one step per staged event.
async fn wait_for_decisions(
    store: &Arc<Store>,
    agent: EntityId,
    staged: &[EntityId],
    subject: &tokio::task::JoinHandle<Result<(), shenko_types::error::ShenkoError>>,
) -> Result<Vec<(u64, SubjectStep, StepDecision)>> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    loop {
        if subject.is_finished() {
            bail!("the subject loop ended before committing the staged input");
        }
        let decisions = store.committed_decisions_after(agent, 0, None, 64)?;
        let covered = staged
            .iter()
            .filter(|event_id| {
                decisions.iter().any(|(_, step, _)| {
                    step.input_plan_ref
                        .as_ref()
                        .and_then(|reference| store.cas.read_object(&reference.digest).ok())
                        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                        .and_then(|input| input["events"].as_array().cloned())
                        .is_some_and(|events| {
                            events
                                .iter()
                                .any(|event| event["event_id"] == json!(event_id))
                        })
                })
            })
            .count();
        if covered == staged.len() && decisions.len() >= staged.len() {
            return Ok(decisions);
        }
        ensure!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {covered}/{} staged events ({} committed steps)",
            staged.len(),
            decisions.len()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// RT18: the recall enters the subject's input sequence as an observation with
/// its source and the recalled message id, and the subject's subsequent
/// committed replies stop referencing the message that no longer exists.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_recall_reaches_the_subject_input_sequence_and_the_subject_stops_referencing_it()
-> Result<()> {
    let scenario = run_scenario("recall", recall_frame()).await?;
    let result = (|| -> Result<()> {
        let message = &scenario.admitted[0];
        let notice = &scenario.admitted[1];
        ensure!(
            message.payload["message_id"] == json!(RECALLED_MESSAGE.to_string()),
            "the conversation message kept its platform id: {}",
            message.payload
        );

        // The notice was admitted through the production ingress with its
        // source and the recalled id intact.
        ensure!(
            notice.source == QQ_SOURCE,
            "the admitted source is {QQ_SOURCE}: {}",
            notice.source
        );
        ensure!(
            notice.payload["provider"] == json!(QQ_CHANNEL_ID)
                && notice.payload["message_id"]
                    == json!(format!(
                        "notice:group_recall:{SPEAKER}:{GROUP}:{RECALLED_MESSAGE}:1700000100"
                    )),
            "the admitted observation is not the recall envelope: {}",
            notice.payload
        );
        ensure!(
            notice.payload["content"]["text"] == json!(RECALL_OBSERVATION),
            "the admitted observation does not name the recalled message: {}",
            notice.payload
        );
        let retained = scenario
            .store
            .inbox_event_original(scenario.agent, notice.event_id)?
            .context("the notice has no durable inbox original")?;
        ensure!(
            retained == *notice,
            "the durable original differs from the admitted event"
        );

        // It is in the sealed input sequence of the subject's next step.
        let (seq, step, decision) = scenario.step_for(notice.event_id)?;
        let input = scenario.sealed_input(step)?;
        let staged = input["events"]
            .as_array()
            .and_then(|events| {
                events
                    .iter()
                    .find(|event| event["event_id"] == json!(notice.event_id))
            })
            .context("the sealed input sequence does not carry the notice")?;
        ensure!(
            staged["source"] == json!(QQ_SOURCE),
            "the input sequence dropped the source: {staged}"
        );
        ensure!(
            staged["payload"]["content"]["text"] == json!(RECALL_OBSERVATION),
            "the input sequence dropped the recalled message id: {staged}"
        );
        let visible = strings_of(&input["payload"]["messages"]);
        ensure!(
            visible.contains(&format!("[event {}]", notice.event_id))
                && visible.contains(RECALL_OBSERVATION)
                && visible.contains(&format!("[{SPEAKER} · 群 {GROUP}]")),
            "the model-visible input sequence does not carry the observation with its origin and recalled id: {visible}"
        );

        // The request the runtime actually sent carries the same observation
        // and stages exactly the events the sealed plan selected.
        let request = scenario.request_staging(notice.event_id)?;
        let wire = strings_of(&request["messages"]);
        ensure!(
            wire.contains(&format!("[event {}]", notice.event_id))
                && wire.contains(RECALL_OBSERVATION)
                && wire.contains(&format!("[{SPEAKER} · 群 {GROUP}]")),
            "the provider request does not carry the observation: {wire}"
        );
        let sealed_ids: BTreeSet<EntityId> = input["events"]
            .as_array()
            .map(|events| {
                events
                    .iter()
                    .filter_map(|event| event["event_id"].as_str()?.parse().ok())
                    .collect()
            })
            .unwrap_or_default();
        ensure!(
            staged_event_ids(&request) == sealed_ids,
            "the wire request stages {:?} while the sealed plan selected {sealed_ids:?}",
            staged_event_ids(&request)
        );

        // The subject saw it and settled it: the event has a durable
        // disposition, so it is not replayed as if nothing happened.
        ensure!(
            decision
                .event_dispositions
                .iter()
                .any(|disposition| disposition.event_id == notice.event_id),
            "the committed decision does not dispose of the notice: {decision:?}"
        );
        ensure!(
            scenario
                .store
                .event_disposition_commit(scenario.agent, notice.event_id)?
                .is_some(),
            "the notice has no committed disposition"
        );

        // RT18's behaviour: the subject referenced the message while it
        // existed, and references it no more once it is gone.
        let (_, message_step, _) = scenario.step_for(message.event_id)?;
        let before = scenario.replies(message_step);
        ensure!(
            before.iter().any(|reply| reply.contains(QUOTE)),
            "the subject never referenced the message while it existed: {before:?}"
        );
        let after = scenario.replies(step);
        ensure!(
            !after.is_empty(),
            "the subject committed no reply for the notice step"
        );
        ensure!(
            !after.iter().any(|reply| reply.contains(QUOTE)),
            "the subject still references the recalled message in step {seq}: {after:?}"
        );
        for (_, later, _) in scenario
            .decisions
            .iter()
            .filter(|(_, later, _)| later.step_no > step.step_no)
        {
            let replies = scenario.replies(later);
            ensure!(
                !replies.iter().any(|reply| reply.contains(QUOTE)),
                "a later step {} references the recalled message: {replies:?}",
                later.step_no
            );
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            scenario.cleanup();
            Ok(())
        }
        Err(error) => Err(error.context(format!("evidence kept in {}", scenario.dir.display()))),
    }
}

/// The same subject, the same conversation and the same wire path, with a
/// notice that withdraws nothing: the reference survives. Without this the
/// assertion above could pass for any reason.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_notice_without_a_recall_leaves_the_subject_referencing_the_message() -> Result<()> {
    let scenario = run_scenario("join", join_frame()).await?;
    let result = (|| -> Result<()> {
        let notice = &scenario.admitted[1];
        ensure!(
            notice.payload["content"]["text"] == json!(format!("加入了群 {GROUP}")),
            "the admitted observation is not the member event: {}",
            notice.payload
        );
        let (_, step, _) = scenario.step_for(notice.event_id)?;
        let input = scenario.sealed_input(step)?;
        let visible = strings_of(&input["payload"]["messages"]);
        ensure!(
            visible.contains(&format!("加入了群 {GROUP}")),
            "the member event is not in the input sequence: {visible}"
        );
        ensure!(
            !visible.contains(RECALL_OBSERVATION),
            "the control run carries a recall it never received: {visible}"
        );
        let replies = scenario.replies(step);
        ensure!(
            replies.iter().any(|reply| reply.contains(QUOTE)),
            "without a recall the subject stopped referencing the message: {replies:?}"
        );
        Ok(())
    })();
    match result {
        Ok(()) => {
            scenario.cleanup();
            Ok(())
        }
        Err(error) => Err(error.context(format!("evidence kept in {}", scenario.dir.display()))),
    }
}

/// An unknown notice keeps its existing `None` classification and creates no
/// subject input. The transport retires only delivery; the raw frame remains
/// retained for audit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unknown_notice_still_classifies_to_nothing() -> Result<()> {
    let mut installation = installation("unknown")?;
    let connector = installation.connector()?;
    let frame = unknown_notice_frame();
    ensure!(
        installation.plugin.classify(QQ_SOURCE, &frame).is_none(),
        "an unknown notice must stay unclassified"
    );
    installation.spool.ingest(frame.clone())?;
    let event = tokio::time::timeout(Duration::from_secs(20), installation.events.recv())
        .await
        .context("the connector never delivered the unknown notice")?
        .context("the connector delivery channel closed")?;
    let event_id = event
        .ingress_id
        .context("the unknown notice has no durable ingress identity")?;
    let admitted = crate::runtime_napcat::napcat_inbox_event(
        &installation.store,
        installation.agent,
        &installation.spool,
        &installation.plugin,
        &Default::default(),
        event,
    )
    .await?;
    connector.stop().await?;
    let result = (|| -> Result<()> {
        ensure!(
            admitted.is_none(),
            "an unknown notice produced subject input"
        );
        ensure!(
            installation
                .store
                .inbox_event_original(installation.agent, event_id)?
                .is_none(),
            "an unknown notice retained a subject inbox original"
        );
        ensure!(
            installation.spool.pending_count()? == 0,
            "an unknown notice remained pending for redelivery"
        );
        let retained = installation.spool.event(event_id)?;
        ensure!(
            retained.consumed,
            "the transport did not retire the unknown notice"
        );
        ensure!(
            retained.disposition_ref.as_deref() == Some("ignored:unclassified_notice"),
            "the unknown notice ignore reason is not typed"
        );
        ensure!(
            retained.raw == frame,
            "the unknown notice raw evidence changed"
        );
        Ok(())
    })();
    match result {
        Ok(()) => {
            let dir = installation.dir.clone();
            drop(installation);
            let _ = std::fs::remove_dir_all(dir);
            Ok(())
        }
        Err(error) => {
            Err(error.context(format!("evidence kept in {}", installation.dir.display())))
        }
    }
}
