//! End-to-end integration tests for the dual-plane `pi-ai` bridge architecture:
//! - Engine control plane in Rust: `probe_http_backend` (`/v1/models`, `/metrics`
//!   Prometheus `vllm:cache_config_info`) -> `Broker::adopt_capabilities` ->
//!   `ResourceDomain` / `KvPoolState`.
//! - Inference data plane via real `node` running `scripts/providers/pi-ai-bridge.mjs`
//!   against a `pi-ai`-contract ESM module (`SHENKO_PI_AI_MODULE`) and a real
//!   loopback HTTP server.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use shenko_broker::admission::{CapacityPool, CapacityProvenance};
use shenko_broker::broker::Broker;
use shenko_broker::capability::DeclaredCapability;
use shenko_broker::compat::{OpenAiCompletionsCompat, ProviderCompat, ThinkingFormat};
use shenko_broker::effort::{OpenAiEffort, ProviderEffort};
use shenko_broker::pi_ai_bridge::{PiAiBridgeConfig, PiAiBridgeProvider};
use shenko_broker::profile::native_backends;
use shenko_broker::registry::ProviderRuntime;
use shenko_broker::request::{
    BrokeredCall, InferenceMessage, InferencePayload, InferencePriority, InferenceRequest,
    InferenceStatus, ProviderBinding, RequestPurpose, TerminationKind, WireErrorCode,
};
use shenko_broker::resource::{ResourceDomain, ResourceDomainIdentity};
use shenko_broker::stream::{
    PublicStreamSink, PublicTextChunk, StreamBatch, StreamIdentity, StreamJournalSink,
    StreamSinkError,
};
use shenko_types::ids::{ControllerEpoch, EntityId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;

const BRIDGE_SCRIPT_REL: &str = "../../scripts/providers/pi-ai-bridge.mjs";
const KV_METRICS: &str = concat!(
    "# HELP vllm:cache_config_info Information of the LLMEngine CacheConfig\n",
    "# TYPE vllm:cache_config_info gauge\n",
    "vllm:cache_config_info{block_size=\"16\",enable_prefix_caching=\"True\",num_gpu_blocks=\"1024\"} 1.0\n",
);

fn bridge_script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(BRIDGE_SCRIPT_REL)
}

/// Write a temporary ESM fixture implementing the `@earendil-works/pi-ai`
/// `streamSimple(model, context, options)` + `onPayload` + `AssistantMessageEvent`
/// contract so the real Node bridge runs end-to-end offline.
struct TempModuleGuard {
    path: PathBuf,
}

impl TempModuleGuard {
    fn new(name: &str, source: &str) -> Self {
        let dir = std::env::temp_dir().join("shenko-pi-ai-bridge-tests");
        std::fs::create_dir_all(&dir).expect("create temp dir for ESM fixture");
        let path = dir.join(format!("{name}-{}.mjs", EntityId::new()));
        std::fs::write(&path, source).expect("write ESM fixture");
        Self { path }
    }
}

impl Drop for TempModuleGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

const PI_AI_FIXTURE_MJS: &str = r#"
export function streamSimple(model, context, options = {}) {
  const events = [];
  const run = async () => {
    if (!options.apiKey) throw new Error("SDK client requires an API key option");
    let payload = {
      model: model.id,
      messages: [
        ...(context.systemPrompt ? [{ role: "system", content: context.systemPrompt }] : []),
        ...context.messages.map((m) => ({
          role: m.role === "assistant" ? "assistant" : "user",
          content: typeof m.content === "string"
            ? m.content
            : m.content.filter((p) => p.type === "text").map((p) => p.text).join(""),
        })),
      ],
      stream: true,
      store: false,
      max_tokens: options.maxTokens ?? model.maxTokens,
    };
    if (typeof options.onPayload === "function") {
      const next = await options.onPayload(payload, model);
      if (next !== undefined) {
        payload = next;
      }
    }
    const headers = {
      "content-type": "application/json",
      ...(model.headers || {}),
      ...(options.headers || {}),
    };
    if (options.apiKey) {
      headers.authorization = `Bearer ${options.apiKey}`;
    }
    const response = await fetch(`${model.baseUrl}/chat/completions`, {
      method: "POST",
      headers,
      body: JSON.stringify(payload),
    });
    if (!response.ok) {
      const text = await response.text();
      return {
        type: "error",
        reason: "error",
        error: { stopReason: "error", errorMessage: `HTTP ${response.status}: ${text}` },
      };
    }
    const body = await response.text();
    let reasoning = "";
    let text = "";
    let stopReason = "stop";
    let usage = { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0 };

    for (const rawLine of body.split(/\r?\n/)) {
      const line = rawLine.trim();
      if (!line.startsWith("data:")) continue;
      const data = line.slice(5).trim();
      if (!data || data === "[DONE]") continue;
      const chunk = JSON.parse(data);
      const choice = chunk.choices?.[0];
      const delta = choice?.delta;
      if (delta?.reasoning_content) {
        reasoning += delta.reasoning_content;
        events.push({ type: "thinking_delta", contentIndex: 0, delta: delta.reasoning_content });
      }
      if (delta?.content) {
        text += delta.content;
        events.push({ type: "text_delta", contentIndex: 1, delta: delta.content });
      }
      if (choice?.finish_reason) {
        stopReason = choice.finish_reason === "length" ? "length" : "stop";
      }
      if (chunk.usage) {
        // Replicate upstream pi-ai OpenAI-compat behavior: `input` is
        // prompt_tokens MINUS cached_tokens. The Shenko bridge must restore
        // raw unsubtracted prompt_tokens per §13.5!
        const cached = chunk.usage.prompt_tokens_details?.cached_tokens ?? 0;
        const prompt = chunk.usage.prompt_tokens ?? 0;
        usage = {
          input: Math.max(0, prompt - cached),
          output: chunk.usage.completion_tokens ?? 0,
          cacheRead: cached,
          cacheWrite: 0,
          totalTokens: prompt + (chunk.usage.completion_tokens ?? 0),
        };
      }
    }

    const content = [];
    if (reasoning) content.push({ type: "thinking", thinking: reasoning });
    if (text) content.push({ type: "text", text });
    return {
      type: "done",
      reason: stopReason,
      message: {
        role: "assistant",
        content,
        api: model.api,
        provider: model.provider,
        model: model.id,
        usage,
        stopReason,
        timestamp: Date.now(),
      },
    };
  };

  return {
    async *[Symbol.asyncIterator]() {
      const terminal = await run();
      for (const ev of events) {
        yield ev;
      }
      yield terminal;
    },
  };
}
"#;

const CRASHING_PI_AI_FIXTURE_MJS: &str = r#"
export function streamSimple() {
  return {
    async *[Symbol.asyncIterator]() {
      yield { type: "text_delta", contentIndex: 0, delta: "partial-before-crash" };
      process.stderr.write("simulated pi-ai crash mid-stream\n");
      process.exit(42);
    },
  };
}
"#;

#[derive(Clone, Default)]
struct RecordedWire {
    chat_requests: Arc<Mutex<Vec<Value>>>,
}

#[derive(Clone)]
struct ServerReply {
    status: u16,
    content_type: String,
    extra_headers: Vec<(String, String)>,
    body: String,
}

async fn start_mock_engine(
    chat_reply: Arc<Mutex<ServerReply>>,
) -> (String, RecordedWire) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback HTTP engine fixture");
    let addr = listener.local_addr().expect("local addr");
    let recorded = RecordedWire::default();
    let recorded_task = recorded.clone();

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let chat_reply = Arc::clone(&chat_reply);
            let recorded_task = recorded_task.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut buf = [0u8; 4096];
                let mut header_end = None;
                let mut content_length = 0usize;
                loop {
                    let Ok(n) = stream.read(&mut buf).await else { return };
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&buf[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let head = String::from_utf8_lossy(&raw[..pos]);
                        for line in head.lines().skip(1) {
                            if let Some((k, v)) = line.split_once(':')
                                && k.eq_ignore_ascii_case("content-length")
                            {
                                content_length = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_length
                    {
                        break;
                    }
                }
                let Some(end) = header_end else { return };
                let head = String::from_utf8_lossy(&raw[..end]);
                let first_line = head.lines().next().unwrap_or_default();
                let path = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body_bytes = &raw[end..raw.len().min(end + content_length)];

                let reply = match path {
                    "/v1/models" => ServerReply {
                        status: 200,
                        content_type: "application/json".into(),
                        extra_headers: Vec::new(),
                        body: json!({
                            "object": "list",
                            "data": [{ "id": "qwen3-32b", "max_model_len": 131_072 }]
                        })
                        .to_string(),
                    },
                    "/metrics" => ServerReply {
                        status: 200,
                        content_type: "text/plain; version=0.0.4".into(),
                        extra_headers: Vec::new(),
                        body: KV_METRICS.to_string(),
                    },
                    "/v1/chat/completions" => {
                        if let Ok(parsed) = serde_json::from_slice::<Value>(body_bytes) {
                            recorded_task
                                .chat_requests
                                .lock()
                                .expect("lock chat_requests")
                                .push(parsed);
                        }
                        chat_reply.lock().expect("lock chat_reply").clone()
                    }
                    _ => ServerReply {
                        status: 404,
                        content_type: "application/json".into(),
                        extra_headers: Vec::new(),
                        body: json!({ "error": "not found" }).to_string(),
                    },
                };

                let mut resp = format!(
                    "HTTP/1.1 {} OK\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
                    reply.status,
                    reply.content_type,
                    reply.body.len()
                );
                for (name, value) in &reply.extra_headers {
                    resp.push_str(&format!("{name}: {value}\r\n"));
                }
                resp.push_str("\r\n");
                let _ = stream.write_all(resp.as_bytes()).await;
                let _ = stream.write_all(reply.body.as_bytes()).await;
                let _ = stream.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), recorded)
}

#[derive(Default)]
struct RecordingJournal {
    batches: Mutex<Vec<StreamBatch>>,
    terminals: Mutex<Vec<shenko_broker::request::TerminationEvidence>>,
}

impl StreamJournalSink for RecordingJournal {
    fn open_stream(
        &self,
        _request_id: EntityId,
        _binding: &ProviderBinding,
    ) -> Result<(), StreamSinkError> {
        Ok(())
    }

    fn append_batch(
        &self,
        _request_id: EntityId,
        batch: &StreamBatch,
    ) -> Result<(), StreamSinkError> {
        self.batches.lock().expect("lock batches").push(batch.clone());
        Ok(())
    }

    fn append_terminal(
        &self,
        _request_id: EntityId,
        terminal: &shenko_broker::request::TerminationEvidence,
    ) -> Result<(), StreamSinkError> {
        self.terminals
            .lock()
            .expect("lock terminals")
            .push(terminal.clone());
        Ok(())
    }

    fn close_stream(&self, _request_id: EntityId) -> Result<(), StreamSinkError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingPublicSink {
    chunks: Mutex<Vec<PublicTextChunk>>,
}

impl PublicStreamSink for RecordingPublicSink {
    fn publish_text(&self, chunk: &PublicTextChunk) -> Result<(), StreamSinkError> {
        self.chunks.lock().expect("lock chunks").push(chunk.clone());
        Ok(())
    }

    fn publish_terminal(
        &self,
        _request_id: EntityId,
        _terminal: &shenko_broker::request::TerminationEvidence,
    ) -> Result<(), StreamSinkError> {
        Ok(())
    }
}

fn make_domain(domain_id: &str) -> Arc<ResourceDomain> {
    ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: domain_id.to_string(),
            engine_identity: "vllm-fixture".into(),
            engine_incarnation: Some("inc-1".into()),
            epoch: 1,
        },
        2,
        CapacityProvenance::Configured,
        None,
        CapacityProvenance::Unknown,
    )
}

#[tokio::test]
async fn pi_ai_bridge_combines_native_kv_probe_on_payload_residency_and_streaming_honesty() {
    let sse_body = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"step 1: check kv slot\\n\"},\"finish_reason\":null}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"step 2: final reasoning answer\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":18,\"prompt_tokens_details\":{\"cached_tokens\":30}}}\n\n",
        "data: [DONE]\n\n",
    );
    let reply = Arc::new(Mutex::new(ServerReply {
        status: 200,
        content_type: "text/event-stream".into(),
        extra_headers: vec![
            ("anthropic-ratelimit-requests-remaining".into(), "42".into()),
            ("x-internal-secret-header".into(), "must-be-dropped".into()),
        ],
        body: sse_body.into(),
    }));
    let (base_url, recorded) = start_mock_engine(reply).await;
    let fixture = TempModuleGuard::new("pi-ai-fixture", PI_AI_FIXTURE_MJS);

    let mut profile = native_backends::vllm(&base_url, "qwen3-32b", "domain.vllm.bridge");
    profile.sdk = Some(shenko_broker::profile::SdkBinding {
        name: "@earendil-works/pi-ai".into(),
        version: "1.7.0".into(),
        default_auth: shenko_broker::profile::AuthMethod::Bearer,
    });
    let config = PiAiBridgeConfig::node_script(bridge_script_path().to_string_lossy())
        .with_pi_ai_module(fixture.path.to_string_lossy())
        .with_timeout_ms(15_000)
        .expect("finite timeout");
    let provider =
        PiAiBridgeProvider::new(profile, None, config).expect("construct pi-ai bridge provider");
    let domain = make_domain("domain.vllm.bridge");
    let (broker, handle) = Broker::with_runtime(Arc::new(provider), Arc::clone(&domain))
        .expect("wire broker with pi-ai bridge runtime");

    // 1. Control plane (native Rust): probe discovers real Prometheus KV slots.
    let snapshot = broker
        .probe_capabilities()
        .await
        .expect("probe_capabilities succeeds");
    assert_eq!(snapshot.observed_kv_units(), Some(1024 * 16));
    assert_eq!(
        snapshot.capacity(CapacityPool::ContextKv).map(|c| c.provenance),
        Some(CapacityProvenance::Configured)
    );
    let pool_before = handle.kv_snapshot();
    assert_eq!(pool_before.capacity_units, Some(1024 * 16));
    assert_eq!(pool_before.provenance, CapacityProvenance::Configured);

    // 2. Data plane (real Node + pi-ai-bridge.mjs + pi-ai onPayload):
    let runner = tokio::spawn(broker.run());
    let conversation_id = EntityId::new();
    let request_id = EntityId::new();
    let (result_tx, result_rx) = oneshot::channel();
    let mut native_options = BTreeMap::new();
    native_options.insert("cache_salt".into(), json!("conv-kv-salt-9"));
    native_options.insert(
        "kv_transfer_params".into(),
        json!({ "do_remote_decode": true }),
    );
    let request = InferenceRequest {
        request_id,
        agent_id: EntityId::new(),
        conversation_id,
        provider_binding: handle.binding().clone(),
        priority: InferencePriority::Subject,
        epoch: ControllerEpoch(1),
        payload: InferencePayload {
            system_prompt: "You are Shenko.".into(),
            messages: vec![InferenceMessage::text("user", "verify dual-plane bridge")],
            max_tokens: Some(256),
            tools: Vec::new(),
            native_options,
        },
        result_tx,
    };

    let journal = Arc::new(RecordingJournal::default());
    let public = Arc::new(RecordingPublicSink::default());
    handle
        .submit_stream(
            BrokeredCall {
                purpose: RequestPurpose::Subject,
                request,
            },
            StreamIdentity {
                literal_content: false,
                direct_content: false,
                message_id: "msg-1".into(),
                part_id: "text/0".into(),
                stream_id: EntityId::new(),
                attempt_id: EntityId::new(),
            },
            Some(journal.clone()),
            Some(public.clone()),
        )
        .expect("submit streamed request");

    let result = result_rx.await.expect("receive broker result");
    handle.request_stop();
    runner.await.expect("join broker");

    assert_eq!(result.status, InferenceStatus::Success);
    assert_eq!(result.termination.kind, TerminationKind::ProviderTerminal);
    assert_eq!(result.termination.stop_reason.as_deref(), Some("stop"));

    // Wire proof: native_options reached the backend verbatim via pi-ai onPayload.
    let wire_reqs = recorded.chat_requests.lock().expect("lock wire_reqs");
    assert_eq!(wire_reqs.len(), 1);
    assert_eq!(wire_reqs[0]["cache_salt"], json!("conv-kv-salt-9"));
    assert_eq!(
        wire_reqs[0]["kv_transfer_params"],
        json!({ "do_remote_decode": true })
    );
    assert_eq!(wire_reqs[0]["model"], json!("qwen3-32b"));

    // #409 reasoning-only preservation + public sink isolation.
    let response = result.response.as_ref().expect("response present");
    assert!(response.content.is_empty());
    assert_eq!(
        response.reasoning.as_deref(),
        Some("step 1: check kv slot\nstep 2: final reasoning answer")
    );
    assert_eq!(
        response.visible_answer(),
        "step 1: check kv slot\nstep 2: final reasoning answer"
    );
    assert!(
        public.chunks.lock().expect("lock public chunks").is_empty(),
        "raw reasoning must never leak to public stream sink"
    );

    // §13.5 usage honesty: raw unsubtracted input_tokens (120, NOT 120-30=90).
    let usage = response.usage.as_ref().expect("usage present");
    assert_eq!(usage.input_tokens, Some(120));
    assert_eq!(usage.output_tokens, Some(18));
    assert_eq!(usage.cache_read_tokens, Some(30));
    assert_eq!(usage.cache_write_tokens, None);

    // Allowlisted quota headers only.
    assert_eq!(
        result.quota_headers,
        vec![("anthropic-ratelimit-requests-remaining".into(), "42".into())]
    );

    // KvPoolState recorded the residency lease with exact demand, reusable
    // allowance, reported usage, and honest affinity gap (the probe never
    // demonstrated cache_salt / kv_transfer_params yet).
    let pool_after = handle.kv_snapshot();
    let lease = pool_after
        .leases
        .get(&conversation_id.to_string())
        .expect("broker recorded KV residency lease for conversation");
    assert_eq!(lease.required_units, 120);
    assert_eq!(lease.reusable_units, 30);
    assert_eq!(lease.recompute_units, 90);
    let reported = lease.reported_usage.expect("reported KV usage present");
    assert_eq!(reported.input_tokens, Some(120));
    assert_eq!(reported.cache_read_tokens, Some(30));
    let gap = lease
        .affinity_gap
        .as_deref()
        .expect("unprobed residency options keep an honest affinity gap");
    assert!(gap.contains("cache_salt"), "gap should name cache_salt: {gap}");
    assert!(
        gap.contains("kv_transfer_params"),
        "gap should name kv_transfer_params: {gap}"
    );
}

#[tokio::test]
async fn pi_ai_bridge_fails_closed_on_reserved_collision_http_errors_and_crash() {
    let reply = Arc::new(Mutex::new(ServerReply {
        status: 200,
        content_type: "text/event-stream".into(),
        extra_headers: Vec::new(),
        body: String::new(),
    }));
    let (base_url, recorded) = start_mock_engine(Arc::clone(&reply)).await;
    let fixture = TempModuleGuard::new("pi-ai-errors", PI_AI_FIXTURE_MJS);

    let profile = native_backends::vllm(&base_url, "qwen3-32b", "domain.vllm.errors");
    let config = PiAiBridgeConfig::node_script(bridge_script_path().to_string_lossy())
        .with_pi_ai_module(fixture.path.to_string_lossy())
        .with_timeout_ms(15_000)
        .expect("finite timeout");
    let provider = PiAiBridgeProvider::new(profile.clone(), None, config).expect("provider");
    let (broker, handle) =
        Broker::with_runtime(Arc::new(provider), make_domain("domain.vllm.errors"))
            .expect("broker");
    let runner = tokio::spawn(broker.run());

    // A. Dynamic onPayload collision (`store` projected as `false` by pi-ai vs
    //    `true` in sealed native_options) must fail closed BEFORE any HTTP call.
    let (tx_a, rx_a) = oneshot::channel();
    let mut colliding = BTreeMap::new();
    colliding.insert("store".into(), json!(true));
    handle
        .submit(InferenceRequest {
            request_id: EntityId::new(),
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(),
            priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: String::new(),
                messages: vec![InferenceMessage::text("user", "collide")],
                max_tokens: Some(64),
                tools: Vec::new(),
                native_options: colliding,
            },
            result_tx: tx_a,
        })
        .expect("submit collision request");
    let res_a = rx_a.await.expect("receive collision result");
    assert_eq!(
        res_a.status,
        InferenceStatus::InvalidRequest {
            code: WireErrorCode::ReservedNativeOption
        }
    );
    assert_eq!(res_a.termination.kind, TerminationKind::NeverDispatched);
    assert!(
        recorded
            .chat_requests
            .lock()
            .expect("lock chat_requests")
            .is_empty(),
        "collision must fail before any HTTP request leaves the bridge"
    );

    // B. Explicit HTTP 429 rejection preserves status + allowlisted quota header.
    *reply.lock().expect("lock reply") = ServerReply {
        status: 429,
        content_type: "application/json".into(),
        extra_headers: vec![("anthropic-ratelimit-tokens-remaining".into(), "0".into())],
        body: json!({ "error": { "message": "rate limited" } }).to_string(),
    };
    let (tx_b, rx_b) = oneshot::channel();
    handle
        .submit(InferenceRequest {
            request_id: EntityId::new(),
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(),
            priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: String::new(),
                messages: vec![InferenceMessage::text("user", "rate limit")],
                max_tokens: Some(64),
                tools: Vec::new(),
                native_options: BTreeMap::new(),
            },
            result_tx: tx_b,
        })
        .expect("submit 429 request");
    let res_b = rx_b.await.expect("receive 429 result");
    assert_eq!(res_b.status, InferenceStatus::Rejected { http_status: 429 });
    assert_eq!(res_b.termination.kind, TerminationKind::TransportRejected);
    assert_eq!(
        res_b.quota_headers,
        vec![("anthropic-ratelimit-tokens-remaining".into(), "0".into())]
    );

    // C. HTTP 503 stays TerminationKind::Unknown (never fake success or rejection).
    *reply.lock().expect("lock reply") = ServerReply {
        status: 503,
        content_type: "text/plain".into(),
        extra_headers: Vec::new(),
        body: "service overloaded".into(),
    };
    let (tx_c, rx_c) = oneshot::channel();
    handle
        .submit(InferenceRequest {
            request_id: EntityId::new(),
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(),
            priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: String::new(),
                messages: vec![InferenceMessage::text("user", "503")],
                max_tokens: Some(64),
                tools: Vec::new(),
                native_options: BTreeMap::new(),
            },
            result_tx: tx_c,
        })
        .expect("submit 503 request");
    let res_c = rx_c.await.expect("receive 503 result");
    assert_eq!(res_c.status, InferenceStatus::Failed);
    assert_eq!(res_c.termination.kind, TerminationKind::Unknown);

    handle.request_stop();
    runner.await.expect("join first broker");

    // D. Mid-stream bridge crash (non-zero exit without `done`) stays Unknown.
    let crash_fixture = TempModuleGuard::new("pi-ai-crash", CRASHING_PI_AI_FIXTURE_MJS);
    let crash_config = PiAiBridgeConfig::node_script(bridge_script_path().to_string_lossy())
        .with_pi_ai_module(crash_fixture.path.to_string_lossy())
        .with_timeout_ms(15_000)
        .expect("finite timeout");
    let crash_provider =
        PiAiBridgeProvider::new(profile, None, crash_config).expect("crash provider");
    let (crash_broker, crash_handle) =
        Broker::with_runtime(Arc::new(crash_provider), make_domain("domain.vllm.crash"))
            .expect("crash broker");
    let crash_runner = tokio::spawn(crash_broker.run());
    let (tx_d, rx_d) = oneshot::channel();
    crash_handle
        .submit(InferenceRequest {
            request_id: EntityId::new(),
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: crash_handle.binding().clone(),
            priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: String::new(),
                messages: vec![InferenceMessage::text("user", "crash")],
                max_tokens: Some(64),
                tools: Vec::new(),
                native_options: BTreeMap::new(),
            },
            result_tx: tx_d,
        })
        .expect("submit crash request");
    let res_d = rx_d.await.expect("receive crash result");
    assert_eq!(res_d.status, InferenceStatus::Failed);
    assert_eq!(res_d.termination.kind, TerminationKind::Unknown);

    crash_handle.request_stop();
    crash_runner.await.expect("join crash broker");
}

#[tokio::test]
async fn pi_ai_bridge_enforces_effort_and_cache_capability_honesty() {
    let sse_body = concat!(
        "data: {\"id\":\"chatcmpl-2\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":80,\"completion_tokens\":5,\"prompt_tokens_details\":{\"cached_tokens\":40}}}\n\n",
        "data: [DONE]\n\n",
    );
    let reply = Arc::new(Mutex::new(ServerReply {
        status: 200,
        content_type: "text/event-stream".into(),
        extra_headers: Vec::new(),
        body: sse_body.into(),
    }));
    let (base_url, _recorded) = start_mock_engine(reply).await;
    let fixture = TempModuleGuard::new("pi-ai-honesty", PI_AI_FIXTURE_MJS);

    let mut profile = native_backends::vllm(&base_url, "qwen3-32b", "domain.vllm.honesty");
    profile.usage.cache_read_tokens_path = None;
    let config = PiAiBridgeConfig::node_script(bridge_script_path().to_string_lossy())
        .with_pi_ai_module(fixture.path.to_string_lossy())
        .with_timeout_ms(15_000)
        .expect("finite timeout");
    let provider = PiAiBridgeProvider::new(profile, None, config).expect("provider");

    // Without declared compat, effort stays unsupported (§13.6 / quota gate).
    assert_eq!(provider.resolve_effort("high"), None);
    // Without cache_read_tokens_path, cache_read_accounting stays UNDECLARED.
    assert_eq!(
        provider.declaration().cache.cache_read_accounting,
        DeclaredCapability::UNDECLARED
    );

    // Even when the backend returns cached_tokens, an undeclared cache_read
    // binding keeps cache_read_tokens = None while preserving raw input_tokens.
    let (tx, _rx) = oneshot::channel();
    let resp = provider
        .complete(&InferenceRequest {
            request_id: EntityId::new(),
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: provider.binding(),
            priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: String::new(),
                messages: vec![InferenceMessage::text("user", "hi")],
                max_tokens: Some(64),
                tools: Vec::new(),
                native_options: BTreeMap::new(),
            },
            result_tx: tx,
        })
        .await
        .expect("complete succeeds");
    assert_eq!(resp.content, "ok");
    let usage = resp.usage.expect("usage present");
    assert_eq!(usage.input_tokens, Some(80));
    assert_eq!(usage.cache_read_tokens, None);

    // Explicit Declared compat unlocks resolve_effort honestly.
    let declared = provider
        .with_compat(ProviderCompat::OpenAiCompletions(OpenAiCompletionsCompat {
            supports_reasoning_effort: Some(true),
            thinking_format: Some(ThinkingFormat::OpenAi),
            ..OpenAiCompletionsCompat::default()
        }))
        .expect("attach declared compat");
    assert_eq!(
        declared.resolve_effort("high"),
        Some(ProviderEffort::OpenAiCompletions {
            format: ThinkingFormat::OpenAi,
            level: OpenAiEffort::High,
        })
    );
}
