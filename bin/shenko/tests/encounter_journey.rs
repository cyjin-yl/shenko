//! One real-process journey for the receive-only encounter channel
//! (decision 0008 §4): a signed card heard on real LAN multicast becomes one
//! durable subject input and one one-to-one IM thread.
//!
//! - Phase A, `shenko start` with no model (the recovery-only runtime): fresh
//!   cards from one peer, a tampered card and garbage leave exactly one
//!   delivered ingress-ledger row and one inbox original, and no key exists.
//! - Phase B, the same installation with a loopback OpenAI-compatible stub:
//!   the subject's real S0 request carries the encounter line, the IM read
//!   model shows one one-to-one thread, and the ledger row is acknowledged
//!   only after the subject's disposition commit.
//! - Phase C, reopen: the delivery loop replays nothing, the resumed subject
//!   never stages the acknowledged encounter again, and there is still one
//!   thread and one inbox original.
//!
//! Each runtime is stopped at a durable subject pause (`shenko runtime
//! pause`), so shutdown never interrupts a step's commit.
//!
//! The stub proves the wire and the durable path, never a model's behavior:
//! its native `dispose` tool calls are scripted, because the shipped contract
//! keeps an input `deferred` (and its ledger row unacknowledged) until the
//! subject disposes of it explicitly.
//! The multicast port is never the product port, so a running Shenko on this
//! host cannot hear the test and the test cannot hear it.
#![cfg(unix)]

#[path = "support/process_runtime.rs"]
mod process_runtime;
#[path = "support/runtime_health.rs"]
mod runtime_health;

use std::{
    collections::BTreeSet,
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream, UdpSocket},
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use process_runtime::{OwnedProcess, append_json};
use runtime_health::{health, http_json};
use serde_json::{Value, json};
use shenko_encounter::{Card, LAN_GROUP, LAN_PORT, SignedCard, SubjectKey};
use shenko_types::ids::EntityId;

const MODEL: &str = "encounter-journey-stub";
const PEER_NAME: &str = "Mika";
const STUB_THOUGHT: &str = "我收到一张相遇名片，对方自称 Mika；身份以名片里的公钥为准。这个通道只接收名片，我先记住这次相遇。";

#[test]
fn verified_lan_card_becomes_one_durable_subject_input_and_im_thread() -> Result<()> {
    let root = std::env::temp_dir().join(format!("shenko-encounter-journey-{}", EntityId::new()));
    fs::create_dir(&root)?;
    let mut observations = json!({});
    let outcome = journey(&root, &mut observations);
    let retained = retain(&root, &outcome, &observations);
    match (outcome, retained) {
        (Ok(()), Ok(())) => {
            fs::remove_dir_all(&root)?;
            Ok(())
        }
        (Err(error), Ok(())) => Err(error.context(format!("evidence kept in {}", root.display()))),
        (Ok(()), Err(retention)) => Err(retention),
        (Err(error), Err(retention)) => {
            Err(error.context(format!("evidence retention also failed: {retention:#}")))
        }
    }
}

fn journey(root: &Path, observations: &mut Value) -> Result<()> {
    // Disjoint from the product port and from the plugin crate's test ranges.
    let lan_port = 48_100 + (std::process::id() % 1000) as u16;
    ensure!(lan_port != LAN_PORT);
    let data = root.join("installation");
    let ui_port = free_port()?;
    let peer = temp_key()?;
    let identity = peer.identity().to_string();
    observations["lan_port"] = json!(lan_port);
    observations["peer_identity"] = json!(identity);

    // Phase A: no model, so the runtime is recovery-only; channel ingress
    // still records and admits.
    let mut runtime = start(root, &data, ui_port, lan_port, None, "phase-a")?;
    let agent = ready(&mut runtime, root, ui_port, "phase-a")?;
    ensure!(
        stdout(root, "phase-a")?.contains("capacity blocked"),
        "a start with no model did not take the recovery-only path"
    );
    let now = chrono::Utc::now().timestamp();
    let first = card(&peer, PEER_NAME, "1", now)?;
    let mut tampered = card(&peer, PEER_NAME, "t", now)?;
    tampered.card = tampered.card.replace(PEER_NAME, "Mikb");
    let announcer = UdpSocket::bind("0.0.0.0:0")?;
    announcer.set_multicast_loop_v4(true)?;
    announcer.set_multicast_ttl_v4(1)?;
    let sent = [
        ("tampered", tampered.to_bytes()?),
        ("garbage", b"not a card".to_vec()),
        ("fresh-1", first.to_bytes()?),
        ("fresh-2", card(&peer, PEER_NAME, "2", now)?.to_bytes()?),
        ("fresh-3", card(&peer, PEER_NAME, "3", now)?.to_bytes()?),
    ];
    for (_, bytes) in &sent {
        announcer.send_to(bytes, (LAN_GROUP, lan_port))?;
    }
    observations["phase_a"]["sent"] =
        json!(sent.iter().map(|(label, _)| *label).collect::<Vec<_>>());
    let ledger_path = data.join(format!("ingress-encounter-encounter-{agent}.sqlite"));
    wait_for(Duration::from_secs(30), "the delivered ledger row", || {
        Ok(ledger_rows(&ledger_path)?
            .iter()
            .any(|row| row.delivered)
            .then_some(()))
    })
    .with_context(|| log_tail(root, "phase-a"))?;
    // The junk was queued before the first fresh card and the repeats after
    // it; give the repeats time to be processed before counting.
    thread::sleep(Duration::from_millis(1500));
    let rows = ledger_rows(&ledger_path)?;
    ensure!(
        rows.len() == 1,
        "expected exactly one ledger row, found {rows:?}"
    );
    let row = &rows[0];
    ensure!(
        row.source == "encounter" && row.delivered && row.disposition.is_none(),
        "{row:?}"
    );
    ensure!(
        row.envelope["actor"]["platform_id"] == identity.as_str(),
        "{row:?}"
    );
    ensure!(
        row.raw["datagram"].as_str().map(str::as_bytes) == Some(first.to_bytes()?.as_slice()),
        "the ledger raw is not the first fresh datagram: {row:?}"
    );
    let originals = inbox_originals(&data)?;
    ensure!(
        originals == 1,
        "expected one encounter inbox original, found {originals}"
    );
    let key_dir = data.join("encounter").exists();
    ensure!(!key_dir, "listening created an encounter key directory");
    // The real bind result reached the durable health and capability facts.
    let facts = encounter_facts(&data)?;
    let listening = format!("{LAN_GROUP}:{lan_port}");
    ensure!(
        facts.iter().any(|(kind, state, detail)| kind == "health"
            && state == "listening"
            && detail["port"] == lan_port),
        "no listening health fact: {facts:?}"
    );
    ensure!(
        facts.iter().any(|(kind, _, detail)| kind == "capabilities"
            && detail["notes"][0]
                .as_str()
                .is_some_and(|note| note.contains(&listening))),
        "the capability fact does not state the listening port: {facts:?}"
    );
    observations["phase_a"]["channel_facts"] = json!(
        facts
            .iter()
            .map(|(kind, state, _)| format!("{kind}:{state}"))
            .collect::<Vec<_>>()
    );
    observations["phase_a"]["ledger_rows"] = json!(rows.len());
    observations["phase_a"]["delivered"] = json!(row.delivered);
    observations["phase_a"]["acked"] = json!(row.disposition.is_some());
    observations["phase_a"]["inbox_originals"] = json!(originals);
    observations["phase_a"]["encounter_key_dir_exists"] = json!(key_dir);
    observations["phase_a"]["event_id"] = json!(row.event_id);
    observations["phase_a"]["message_id"] = row.envelope["message_id"].clone();
    stop(&mut runtime, root, "phase-a")?;

    // Phase B: the same installation selects a primary against a loopback
    // stub. The announcer stays silent.
    let model = StubModel::start(root)?;
    let mut runtime = start(
        root,
        &data,
        ui_port,
        lan_port,
        Some(model.address),
        "phase-b",
    )?;
    ready(&mut runtime, root, ui_port, "phase-b")?;
    let request = wait_for(
        Duration::from_secs(120),
        "an S0 request with the encounter line",
        || {
            Ok(model.bodies().into_iter().enumerate().find(|(_, body)| {
                strings(body).iter().any(|text| {
                    text.contains(&identity)
                        && text.contains(&format!("\"{PEER_NAME}\""))
                        && text.contains("[相遇 · lan.multicast")
                })
            }))
        },
    )
    .with_context(|| log_tail(root, "phase-b"))?;
    let thread_key = serde_json::to_string(&(
        "encounter",
        format!("encounter:{agent}"),
        None::<String>,
        "encounter",
        identity.as_str(),
    ))?;
    let conversation = wait_for(Duration::from_secs(60), "the encounter IM thread", || {
        let rows = encounter_messages(ui_port)?;
        Ok((!rows.is_empty()).then_some(rows))
    })
    .with_context(|| log_tail(root, "phase-b"))?;
    ensure!(
        conversation.len() == 1,
        "expected one encounter message: {conversation:?}"
    );
    let message = &conversation[0];
    ensure!(message["direction"] == "inbound", "{message}");
    ensure!(message["thread_shape"] == "one_to_one", "{message}");
    ensure!(message["thread_key"] == thread_key.as_str(), "{message}");
    ensure!(message["sender_id"] == identity.as_str(), "{message}");
    ensure!(message["sender_name"] == PEER_NAME, "{message}");
    ensure!(message["message_id"] == row.event_id.as_str(), "{message}");
    let acked = wait_for(
        Duration::from_secs(120),
        "the S1-gated ledger acknowledgement",
        || {
            let rows = ledger_rows(&ledger_path)?;
            Ok(rows
                .iter()
                .all(|row| row.disposition.is_some())
                .then_some(rows))
        },
    )
    .with_context(|| log_tail(root, "phase-b"))?;
    ensure!(acked.len() == 1, "{acked:?}");
    let originals = inbox_originals(&data)?;
    ensure!(
        originals == 1,
        "expected one encounter inbox original, found {originals}"
    );
    ensure!(
        !stdout(root, "phase-b")?.contains("capacity blocked"),
        "phase B stayed recovery-only"
    );
    observations["phase_b"]["s0_request_index"] = json!(request.0);
    observations["phase_b"]["conversation"] = Value::Array(conversation.clone());
    observations["phase_b"]["ledger_disposition_ref"] = json!(acked[0].disposition);
    observations["phase_b"]["inbox_originals"] = json!(originals);
    // Stop at a durable subject boundary, so shutdown never interrupts a
    // step's commit. The pause also holds across the reopen below.
    let pause = EntityId::new();
    let paused = pause_subject(root, &data, pause).with_context(|| log_tail(root, "phase-b"))?;
    observations["phase_b"]["model_requests_seen"] = json!(model.bodies().len());
    observations["phase_b"]["paused_at"] = paused["boundary_at"].clone();
    stop(&mut runtime, root, "phase-b")?;

    // Phase C: reopen. Nothing is re-admitted or duplicated.
    let before = model.bodies().len();
    let mut runtime = start(
        root,
        &data,
        ui_port,
        lan_port,
        Some(model.address),
        "phase-c",
    )?;
    ready(&mut runtime, root, ui_port, "phase-c")?;
    // The subject stays paused; the ingress delivery loop (a 250 ms tick)
    // replays the reopened ledger. Read back after several of its passes.
    thread::sleep(Duration::from_secs(2));
    let reopened = encounter_messages(ui_port)?;
    ensure!(
        reopened == conversation,
        "reopen changed the encounter thread: {reopened:?}"
    );
    let rows = ledger_rows(&ledger_path)?;
    ensure!(
        rows.len() == 1 && rows[0].event_id == row.event_id && rows[0].disposition.is_some(),
        "reopen changed the ledger: {rows:?}"
    );
    let originals = inbox_originals(&data)?;
    ensure!(
        originals == 1,
        "reopen duplicated the inbox original: {originals}"
    );
    ensure!(
        !data.join("encounter").exists(),
        "reopen created an encounter key directory"
    );
    let while_paused = model.bodies().len() - before;
    ensure!(
        while_paused == 0,
        "the paused subject called the model {while_paused} time(s) after reopen"
    );
    // Resume, let the reopened subject take turns, then pause it again.
    control(root, &data, &["resume", &pause.to_string()], "resume")?;
    wait_for(
        Duration::from_secs(60),
        "a turn of the resumed subject",
        || Ok((model.bodies().len() > before).then_some(())),
    )
    .with_context(|| log_tail(root, "phase-c"))?;
    pause_subject(root, &data, EntityId::new()).with_context(|| log_tail(root, "phase-c"))?;
    let encounter_event: EntityId = row.event_id.parse()?;
    let turns = model.bodies()[before..].to_vec();
    let restaged = turns
        .iter()
        .filter(|body| staged_events(body).contains(&encounter_event))
        .count();
    ensure!(
        restaged == 0,
        "the resumed subject staged the acknowledged encounter again"
    );
    ensure!(
        encounter_messages(ui_port)? == conversation && inbox_originals(&data)? == 1,
        "the resumed subject changed the encounter thread or its original"
    );
    observations["phase_c"]["conversation_unchanged"] = json!(true);
    observations["phase_c"]["ledger_rows"] = json!(rows.len());
    observations["phase_c"]["inbox_originals"] = json!(originals);
    observations["phase_c"]["model_requests_while_paused"] = json!(while_paused);
    observations["phase_c"]["turns_after_resume"] = json!(turns.len());
    observations["phase_c"]["turns_restaging_the_encounter"] = json!(restaged);
    stop(&mut runtime, root, "phase-c")?;
    model.finish()
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

/// A fresh peer key; its file is removed once loaded, so the test keeps no
/// key material behind.
fn temp_key() -> Result<SubjectKey> {
    let dir =
        std::env::temp_dir().join(format!("shenko-encounter-journey-key-{}", EntityId::new()));
    let key = SubjectKey::load_or_create(&dir.join("peer.pk8"))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    fs::remove_dir_all(&dir)?;
    Ok(key)
}

fn card(key: &SubjectKey, name: &str, nonce: &str, issued_at: i64) -> Result<SignedCard> {
    Card {
        v: 1,
        identity: key.identity().clone(),
        display_name: name.into(),
        capabilities: vec![],
        endpoint: None,
        issued_at,
        nonce: nonce.into(),
    }
    .sign(key)
    .map_err(|error| anyhow::anyhow!("{error}"))
}

fn start(
    root: &Path,
    data: &Path,
    ui_port: u16,
    lan_port: u16,
    model: Option<SocketAddr>,
    label: &str,
) -> Result<OwnedProcess> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shenko"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // The endpoints surface keeps its private keys under the node's own
        // config directory; a sanitized process has to name one.
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .arg("--data-dir")
        .arg(data)
        .args(["--log", "info"])
        .args(["start", "--port", &ui_port.to_string()])
        .args(["--encounter-lan", &lan_port.to_string()]);
    if let Some(model) = model {
        command
            .env("SHENKO_USE_LOCAL_MODEL", "1")
            .env("SHENKO_LOCAL_MODEL_URL", format!("http://{model}"))
            .env("SHENKO_LOCAL_MODEL", MODEL);
    }
    OwnedProcess::spawn(&mut command, root, label)
}

/// Wait for the real UI (the same `/health` readiness as the other runtime
/// journeys) and return the subject id it reports.
fn ready(runtime: &mut OwnedProcess, root: &Path, port: u16, label: &str) -> Result<String> {
    let deadline = Instant::now() + Duration::from_secs(120);
    while Instant::now() < deadline {
        if let Some(status) = runtime.poll()? {
            anyhow::bail!(
                "{label} exited before readiness ({status}): {}",
                log_tail(root, label)
            );
        }
        if let Ok(status) = health(port)
            && status["status"] == "ok"
            && let Ok(value) = http_json(port, "/api/self", None)
            && let Some(subject) = value["subject_id"].as_str()
        {
            return Ok(subject.to_string());
        }
        thread::sleep(Duration::from_millis(50));
    }
    anyhow::bail!(
        "{label} UI readiness deadline exceeded: {}",
        log_tail(root, label)
    )
}

/// Ask the running subject to pause after its current step and wait until
/// the durable boundary is recorded.
fn pause_subject(root: &Path, data: &Path, request: EntityId) -> Result<Value> {
    let request = request.to_string();
    control(root, data, &["pause", "--request-id", &request], "pause")?;
    wait_for(Duration::from_secs(60), "the durable subject pause", || {
        let status = control(root, data, &["status", &request], "pause-status")?;
        Ok((status["state"] == "paused" && status["boundary_at"].is_object()).then_some(status))
    })
}

/// One `shenko runtime` control call against the running installation.
fn control(root: &Path, data: &Path, arguments: &[&str], label: &str) -> Result<Value> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shenko"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .arg("--data-dir")
        .arg(data)
        .args(["--log", "warn", "runtime"])
        .args(arguments);
    let status = OwnedProcess::spawn(&mut command, root, label)?.finish(Duration::from_secs(30))?;
    let stderr = fs::read_to_string(root.join(format!("{label}.stderr"))).unwrap_or_default();
    ensure!(
        status.success(),
        "runtime {arguments:?} failed ({status}): {stderr}"
    );
    Ok(serde_json::from_slice(&fs::read(
        root.join(format!("{label}.stdout")),
    )?)?)
}

fn stop(runtime: &mut OwnedProcess, root: &Path, label: &str) -> Result<()> {
    let (status, killed) = runtime.stop(libc::SIGINT, Duration::from_secs(30))?;
    ensure!(
        status.success() && !killed,
        "{label} did not stop cleanly ({status}, killed={killed}): {}",
        log_tail(root, label)
    );
    Ok(())
}

fn stdout(root: &Path, label: &str) -> Result<String> {
    Ok(fs::read_to_string(root.join(format!("{label}.stdout")))?)
}

fn log_tail(root: &Path, label: &str) -> String {
    let stderr = fs::read_to_string(root.join(format!("{label}.stderr"))).unwrap_or_default();
    let tail: String = stderr
        .chars()
        .rev()
        .take(4000)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{label} stderr tail:\n{tail}")
}

fn wait_for<T>(
    timeout: Duration,
    what: &str,
    mut probe: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    let deadline = Instant::now() + timeout;
    let mut last_error = None;
    while Instant::now() < deadline {
        match probe() {
            Ok(Some(value)) => return Ok(value),
            Ok(None) => {}
            Err(error) => last_error = Some(format!("{error:#}")),
        }
        thread::sleep(Duration::from_millis(100));
    }
    anyhow::bail!("timed out waiting for {what} (last error: {last_error:?})")
}

#[derive(Debug)]
struct LedgerRow {
    event_id: String,
    source: String,
    envelope: Value,
    raw: Value,
    delivered: bool,
    disposition: Option<String>,
}

/// Read the plugin's ingress ledger without writing to it.
fn ledger_rows(path: &Path) -> Result<Vec<LedgerRow>> {
    let connection =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut statement = connection.prepare(
        "SELECT event_id, source, body, delivered_at, disposition_ref FROM adapter_ingress ORDER BY seq",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (event_id, source, body, delivered_at, disposition) = row?;
        let body: Value = serde_json::from_str(&body)?;
        out.push(LedgerRow {
            event_id,
            source,
            envelope: body["envelope"].clone(),
            raw: body["raw"].clone(),
            delivered: delivered_at.is_some(),
            disposition,
        });
    }
    Ok(out)
}

/// The installation's live Store, opened read-only.
fn store_db(data: &Path) -> Result<rusqlite::Connection> {
    let slot = shenko_update::slots::resolve_live_slot(data)?.unwrap_or_else(|| data.to_path_buf());
    Ok(rusqlite::Connection::open_with_flags(
        slot.join(shenko_update::SLOT_DB_FILENAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?)
}

/// How many durable `encounter` inbox originals the Store holds.
fn inbox_originals(data: &Path) -> Result<i64> {
    let connection = store_db(data)?;
    Ok(connection.query_row(
        "SELECT count(*) FROM inbox_events WHERE source = 'encounter'",
        [],
        |row| row.get(0),
    )?)
}

/// The `encounter` channel facts the Store holds: (kind, state, detail).
fn encounter_facts(data: &Path) -> Result<Vec<(String, String, Value)>> {
    let connection = store_db(data)?;
    let mut statement = connection.prepare(
        "SELECT kind, state, detail FROM channel_runtime_facts WHERE channel = 'encounter' \
         ORDER BY created_seq, fact_id",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (kind, state, detail) = row?;
        out.push((kind, state, serde_json::from_str(&detail)?));
    }
    Ok(out)
}

fn encounter_messages(port: u16) -> Result<Vec<Value>> {
    let page = http_json(port, "/api/conversations", None)?;
    ensure!(
        page["available"] == true,
        "conversations unavailable: {page}"
    );
    Ok(page["messages"]
        .as_array()
        .context("conversation messages")?
        .iter()
        .filter(|message| message["channel"] == "encounter")
        .cloned()
        .collect())
}

/// 本轮新呈现的输入在上次 assistant 回合之后，末尾可以跟着运行时边界。
fn staged_events(body: &[u8]) -> BTreeSet<EntityId> {
    let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let mut texts = Vec::new();
    if let Some(messages) = request["messages"].as_array() {
        for message in messages.iter().rev().take_while(|message| message["role"] != "assistant") {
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

/// Every string inside a JSON request body.
fn strings(body: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    if let Ok(value) = serde_json::from_slice::<Value>(body) {
        walk_strings(&value, &mut out);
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

/// The stub's scripted answer: one plain thought, plus the explicit native
/// `dispose` tool call the shipped contract requires for each event staged in
/// the current turn. Without it the product keeps the event deferred and its
/// ledger row unacknowledged, as it should.
fn scripted_reply(events: &BTreeSet<EntityId>) -> (String, Vec<Value>) {
    let calls = events
        .iter()
        .map(|event| {
            json!({"id": format!("dispose-{event}"), "type": "function", "function": {
                "name": "dispose",
                "arguments": json!({"event_id": event, "disposition": "acknowledged"}).to_string()
            }})
        })
        .collect();
    (STUB_THOUGHT.to_string(), calls)
}

/// A loopback OpenAI-compatible stub. It answers model discovery, records
/// every chat request body and answers each turn with a scripted thought
/// that disposes of the events the turn staged.
struct StubModel {
    address: SocketAddr,
    state: Arc<StubState>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

struct StubState {
    root: PathBuf,
    bodies: Mutex<Vec<Vec<u8>>>,
    stop: AtomicBool,
}

impl StubModel {
    fn start(root: &Path) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let state = Arc::new(StubState {
            root: root.to_path_buf(),
            bodies: Mutex::new(Vec::new()),
            stop: AtomicBool::new(false),
        });
        let shared = Arc::clone(&state);
        let worker = thread::spawn(move || -> Result<()> {
            while !shared.stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let shared = Arc::clone(&shared);
                        // A slow turn must not block discovery probes.
                        thread::spawn(move || {
                            if let Err(error) = serve(stream, &shared) {
                                eprintln!("stub model connection failed: {error:#}");
                            }
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            Ok(())
        });
        Ok(Self {
            address,
            state,
            worker: Some(worker),
        })
    }

    fn bodies(&self) -> Vec<Vec<u8>> {
        self.state
            .bodies
            .lock()
            .map(|bodies| bodies.clone())
            .unwrap_or_default()
    }

    fn finish(mut self) -> Result<()> {
        self.state.stop.store(true, Ordering::Release);
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| anyhow::anyhow!("stub model panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for StubModel {
    fn drop(&mut self) {
        self.state.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve(mut stream: TcpStream, state: &StubState) -> Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut wire = Vec::new();
    let mut buffer = [0_u8; 8192];
    let (head, body) = loop {
        let count = match stream.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(count) => count,
            // A probe that connects and gives up is not a test failure.
            Err(_) => return Ok(()),
        };
        wire.extend_from_slice(&buffer[..count]);
        let Some(end) = wire.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&wire[..end]).into_owned();
        let length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>())
            })
            .transpose()?
            .unwrap_or(0);
        if wire.len() >= end + 4 + length {
            break (head, wire[end + 4..end + 4 + length].to_vec());
        }
    };
    let (content_type, reply) = if head.starts_with("GET /v1/models ") {
        let models = json!({"object": "list", "data": [{"id": MODEL, "object": "model", "max_model_len": 65536}]});
        ("application/json", models.to_string())
    } else if head.starts_with("POST /v1/chat/completions ") {
        let number = {
            let mut recorded = state
                .bodies
                .lock()
                .map_err(|_| anyhow::anyhow!("stub body log poisoned"))?;
            recorded.push(body.clone());
            recorded.len() - 1
        };
        fs::write(
            state.root.join(format!("model-{number:03}.request.json")),
            &body,
        )?;
        let events = staged_events(&body);
        // Keep the subject's idle turns from spinning the host.
        thread::sleep(Duration::from_millis(200));
        let (thought, calls) = scripted_reply(&events);
        let finish = if calls.is_empty() { "stop" } else { "tool_calls" };
        let streaming = serde_json::from_slice::<Value>(&body)
            .map(|request| request["stream"] == true)
            .unwrap_or(false);
        let usage = json!({"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2});
        if streaming {
            let chunk = |delta: Value, finish: Value| {
                json!({"id": "encounter-journey", "object": "chat.completion.chunk", "created": 0,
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
                    .collect::<Vec<_>>());
            }
            let response = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                chunk(delta, Value::Null),
                last
            );
            ("text/event-stream", response)
        } else {
            let completion = json!({"id": "encounter-journey", "object": "chat.completion", "created": 0,
                "model": MODEL, "choices": [{"index": 0, "message": {"role": "assistant", "content": thought,
                "tool_calls": calls}, "finish_reason": finish}], "usage": usage});
            ("application/json", completion.to_string())
        }
    } else {
        let _ = stream
            .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        return Ok(());
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
        reply.len()
    );
    // A client that already gave up (shutdown, deadline) only loses its answer.
    let _ = stream.write_all(response.as_bytes());
    Ok(())
}

/// Keep what this journey observed: logs, request bodies and the result,
/// with the source revision. Never the installation itself.
fn retain(root: &Path, outcome: &Result<()>, observations: &Value) -> Result<()> {
    let result = json!({
        "journey_passed": outcome.is_ok(),
        "error": outcome.as_ref().err().map(|error| format!("{error:#}")),
        "source_revision": std::env::var("SHENKO_SOURCE_REVISION").ok(),
        "observations": observations,
        "model": "loopback stub; proves the wire, not model behavior",
    });
    fs::write(
        root.join("result.json"),
        serde_json::to_vec_pretty(&result)?,
    )?;
    append_json(&root.join("journey.jsonl"), &result)?;
    if let Some(destination) = std::env::var_os("SHENKO_ENCOUNTER_EVIDENCE") {
        let destination = PathBuf::from(destination);
        fs::create_dir_all(&destination)?;
        let names: BTreeSet<_> = fs::read_dir(root)?
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
            .map(|entry| entry.file_name())
            .collect();
        for name in names {
            fs::copy(root.join(&name), destination.join(&name))?;
        }
    }
    Ok(())
}
