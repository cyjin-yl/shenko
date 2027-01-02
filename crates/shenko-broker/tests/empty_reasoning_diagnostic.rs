//! Controlled read-only zero-PII diagnostic for Item 680 (`[P2-1]` empty
//! reasoning audit against an OpenAI-compatible local model endpoint).
//!
//! Runs strictly offline-skipped unless `SHENKO_EMPTY_REASONING_AUDIT_RUN=1`
//! and `SHENKO_LOCAL_MODEL_URL` / `SHENKO_LOCAL_MODEL` are set. When enabled,
//! executes purely synthetic, zero-PII `tool_calls` turns sequentially (caller
//! should pass `--test-threads=1` while holding the endpoint lock) through
//! Shenko's real `LocalModelProvider` wire path and inspects verbatim SSE /
//! JSON responses for:
//!   - server-returned `reasoning_content` / `reasoning` / `reasoning_text` /
//!     `reasoning_details` / `thinking` presence, emptiness, or nullness
//!   - whether `<think>...</think>` ever lands inside `content`
//!   - whether `StreamAccumulator` and `extract_reasoning_from_raw_response()`
//!     ever disagree
//!   - input features correlated with empty reasoning (short direct tool call,
//!     multi-turn tool follow-up with/without prior `reasoning_content`,
//!     casual chatter `dispose(ignored)`, ambiguous multi-tool decision)

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use serde::Serialize;
use serde_json::{Value, json};
use shenko_broker::local_provider::LocalModelProvider;
use shenko_broker::request::{
    InferenceMessage, InferencePart, InferencePayload, InferencePriority, InferenceRequest,
    ProviderBinding,
};
use shenko_broker::stream::{BoundedStreamPublisher, StreamIdentity};
use shenko_types::ids::{ControllerEpoch, EntityId};
use shenko_types::subject::{extract_reasoning_from_raw_response, raw_response_frames};
use tokio::sync::oneshot;

const SYSTEM_PROMPT: &str = concat!(
    "你是虚构离线测试助手 nova-audit，用于验证原生工具调用与思考输出行为。\n",
    "你只通过提供的函数工具执行动作：\n",
    "- dispose_event：登记你对当前输入事件的处理结论（acknowledged / deferred / ignored）。\n",
    "- send_reply：仅在确实需要回复某个会话时发送可见回复。\n",
    "- record_note：记录一条备忘。\n",
    "- lookup_record：查询本地离线台账或日志条目。\n",
    "规则：\n",
    "1. 每次收到输入事件，都应调用 dispose_event 明确处置该 event_id。\n",
    "2. 群内与你无关的日常闲聊不要回复，只需调用 dispose_event(disposition=\"ignored\")。\n",
    "3. 涉及先核实再决定的请求，先调用 lookup_record 查明事实再决定是否回复。"
);

fn synthetic_tools() -> Vec<Value> {
    vec![
        json!({
            "type": "function",
            "function": {
                "name": "dispose_event",
                "description": "Record disposition for an incoming event.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "event_id": { "type": "string" },
                        "disposition": { "type": "string", "enum": ["acknowledged", "deferred", "ignored"] },
                        "reason": { "type": "string" }
                    },
                    "required": ["event_id", "disposition"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "send_reply",
                "description": "Send a reply message to a synthetic conversation.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "room_id": { "type": "string" },
                        "text": { "type": "string" }
                    },
                    "required": ["room_id", "text"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "record_note",
                "description": "Save a synthetic reminder or note.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "topic": { "type": "string" },
                        "body": { "type": "string" }
                    },
                    "required": ["topic", "body"]
                }
            }
        }),
        json!({
            "type": "function",
            "function": {
                "name": "lookup_record",
                "description": "Look up a synthetic offline ledger or log record.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" }
                    },
                    "required": ["query"]
                }
            }
        }),
    ]
}

struct DiagnosticCase {
    id: &'static str,
    archetype: &'static str,
    prior_assistant_had_reasoning: Option<bool>,
    messages: Vec<InferenceMessage>,
}

fn assistant_tool_call_message(
    call_id: &str,
    tool_name: &str,
    arguments: Value,
    prior_reasoning: Option<&str>,
) -> InferenceMessage {
    let mut parts = Vec::new();
    if let Some(reasoning) = prior_reasoning {
        parts.push(InferencePart::Thinking {
            text: reasoning.to_string(),
        });
    }
    parts.push(InferencePart::ToolCall {
        id: call_id.to_string(),
        name: tool_name.to_string(),
        arguments,
    });
    InferenceMessage {
        role: "assistant".to_string(),
        parts,
    }
}

fn tool_result_message(call_id: &str, tool_name: &str, body: &str) -> InferenceMessage {
    InferenceMessage {
        role: "tool".to_string(),
        parts: vec![InferencePart::ToolResult {
            tool_call_id: call_id.to_string(),
            tool_name: tool_name.to_string(),
            content: body.to_string(),
            is_error: false,
        }],
    }
}

fn primary_cases() -> Vec<DiagnosticCase> {
    vec![
        // Archetype A: short direct tool call (4 trials)
        DiagnosticCase {
            id: "short_direct_01",
            archetype: "short_direct_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-s01 | dm-alpha] 帮我记一条备忘：周五下午三点核对离线样例清单。",
            )],
        },
        DiagnosticCase {
            id: "short_direct_02",
            archetype: "short_direct_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-s02 | dm-beta] 记一下：测试机 02 的固件编号是 fw-2027-01a。",
            )],
        },
        DiagnosticCase {
            id: "short_direct_03",
            archetype: "short_direct_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-s03 | dm-gamma] 查一下台账里 batch-404 的归档状态。",
            )],
        },
        DiagnosticCase {
            id: "short_direct_04",
            archetype: "short_direct_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-s04 | dm-delta] 帮我把「周一早晨九点检查备份校验和」记进备忘，再回我一句已记下。",
            )],
        },
        // Archetype B1: multi-turn tool follow-up WITH prior reasoning_content (2 trials)
        DiagnosticCase {
            id: "multiturn_with_prior_reasoning_01",
            archetype: "multi_turn_tool_with_prior_reasoning",
            prior_assistant_had_reasoning: Some(true),
            messages: vec![
                InferenceMessage::text(
                    "user",
                    "[event evt-m01 | room-lab-01] 查一下夜间批次 job-77 的结果，正常就回复一句正常。",
                ),
                assistant_tool_call_message(
                    "call_prev_m01",
                    "lookup_record",
                    json!({ "query": "job-77" }),
                    Some("用户要求先查夜间批次 job-77 的结果，再决定回复内容，先调用 lookup_record。"),
                ),
                tool_result_message(
                    "call_prev_m01",
                    "lookup_record",
                    r#"{"job":"job-77","status":"ok","warnings":0}"#,
                ),
                InferenceMessage::text(
                    "user",
                    "工具结果已返回，请根据结果完成本轮动作并处置事件 evt-m01。",
                ),
            ],
        },
        DiagnosticCase {
            id: "multiturn_with_prior_reasoning_02",
            archetype: "multi_turn_tool_with_prior_reasoning",
            prior_assistant_had_reasoning: Some(true),
            messages: vec![
                InferenceMessage::text(
                    "user",
                    "[event evt-m02 | room-lab-02] 查一下库存台账里的 sensor-k9 剩余数量，顺便记到备忘并告诉我。",
                ),
                assistant_tool_call_message(
                    "call_prev_m02",
                    "lookup_record",
                    json!({ "query": "sensor-k9" }),
                    Some("需要先查询 sensor-k9 的剩余数量，然后再记录备忘并回复用户。"),
                ),
                tool_result_message(
                    "call_prev_m02",
                    "lookup_record",
                    r#"{"item":"sensor-k9","remaining":14,"warehouse":"shelf-B3"}"#,
                ),
                InferenceMessage::text(
                    "user",
                    "工具结果已返回，请完成备忘、回复与事件 evt-m02 处置。",
                ),
            ],
        },
        // Archetype B2: multi-turn tool follow-up WITHOUT prior reasoning_content (2 trials)
        DiagnosticCase {
            id: "multiturn_without_prior_reasoning_01",
            archetype: "multi_turn_tool_without_prior_reasoning",
            prior_assistant_had_reasoning: Some(false),
            messages: vec![
                InferenceMessage::text(
                    "user",
                    "[event evt-m03 | room-lab-03] 查一下夜间批次 job-88 的结果，正常就回复一句正常。",
                ),
                assistant_tool_call_message(
                    "call_prev_m03",
                    "lookup_record",
                    json!({ "query": "job-88" }),
                    None,
                ),
                tool_result_message(
                    "call_prev_m03",
                    "lookup_record",
                    r#"{"job":"job-88","status":"ok","warnings":0}"#,
                ),
                InferenceMessage::text(
                    "user",
                    "工具结果已返回，请根据结果完成本轮动作并处置事件 evt-m03。",
                ),
            ],
        },
        DiagnosticCase {
            id: "multiturn_without_prior_reasoning_02",
            archetype: "multi_turn_tool_without_prior_reasoning",
            prior_assistant_had_reasoning: Some(false),
            messages: vec![
                InferenceMessage::text(
                    "user",
                    "[event evt-m04 | room-lab-04] 查一下库存台账里的 sensor-m2 剩余数量，顺便记到备忘并告诉我。",
                ),
                assistant_tool_call_message(
                    "call_prev_m04",
                    "lookup_record",
                    json!({ "query": "sensor-m2" }),
                    None,
                ),
                tool_result_message(
                    "call_prev_m04",
                    "lookup_record",
                    r#"{"item":"sensor-m2","remaining":7,"warehouse":"shelf-C1"}"#,
                ),
                InferenceMessage::text(
                    "user",
                    "工具结果已返回，请完成备忘、回复与事件 evt-m04 处置。",
                ),
            ],
        },
        // Archetype C: casual group chatter -> ignore (4 trials)
        DiagnosticCase {
            id: "casual_ignore_01",
            archetype: "casual_chatter_ignore",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-c01 | group room-cafe-01 | sender member-alpha] @member-beta 中午去食堂二楼吃面吗？",
            )],
        },
        DiagnosticCase {
            id: "casual_ignore_02",
            archetype: "casual_chatter_ignore",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-c02 | group room-cafe-01 | sender member-beta] 哈哈刚下完雨外面风好大，我带伞了。",
            )],
        },
        DiagnosticCase {
            id: "casual_ignore_03",
            archetype: "casual_chatter_ignore",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-c03 | group room-cafe-02 | sender member-gamma] 咖啡机豆子好像快见底了，等会儿谁顺路补一下。",
            )],
        },
        DiagnosticCase {
            id: "casual_ignore_04",
            archetype: "casual_chatter_ignore",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-c04 | group room-cafe-02 | sender member-delta] 收到，我下班路过楼下超市买两包。",
            )],
        },
        // Archetype D: nuanced conditional tool decision (4 trials)
        DiagnosticCase {
            id: "nuanced_decision_01",
            archetype: "ambiguous_decision_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-d01 | room-ops-01] 如果昨晚定时同步任务 sync-night-12 没有报错就只记一条备忘别在群里刷屏；只有真报错了才发群回复。你先查一下。",
            )],
        },
        DiagnosticCase {
            id: "nuanced_decision_02",
            archetype: "ambiguous_decision_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-d02 | room-ops-02] 有人提到工单 ticket-509 已经关闭，但我不确定是不是看错编号了，先查台账确认，别急着在群里下结论。",
            )],
        },
        DiagnosticCase {
            id: "nuanced_decision_03",
            archetype: "ambiguous_decision_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-d03 | room-ops-03] 对比一下台账里 archive-2026Q4 和 archive-2027Q1 哪份还没归档完成，先查第一份。",
            )],
        },
        DiagnosticCase {
            id: "nuanced_decision_04",
            archetype: "ambiguous_decision_tool_call",
            prior_assistant_had_reasoning: None,
            messages: vec![InferenceMessage::text(
                "user",
                "[event evt-d04 | room-ops-04] 刚才群里说的那个临时维护窗口到底是周三还是周四？先别猜，去台账里查 maintenance-window。",
            )],
        },
    ]
}

#[derive(Debug, Default, Serialize)]
struct ReasoningFieldStats {
    non_empty_string_frames: usize,
    empty_string_frames: usize,
    null_frames: usize,
    non_string_frames: usize,
}

#[derive(Debug, Serialize)]
struct TurnRecord {
    case_id: String,
    archetype: String,
    transport_mode: String,
    chat_template_kwargs: Option<Value>,
    prior_assistant_had_reasoning: Option<bool>,
    ok: bool,
    error: Option<String>,
    stop_reason: Option<String>,
    tool_calls_count: usize,
    tool_call_names: Vec<String>,
    content_bytes: usize,
    content_has_think_open: bool,
    content_has_think_close: bool,
    broker_reasoning_bytes: Option<usize>,
    subject_types_reasoning_bytes: Option<usize>,
    broker_vs_types_text_equal: bool,
    broker_vs_types_mismatch: bool,
    reasoning_empty: bool,
    total_sse_frames: usize,
    first_non_role_delta_kind: Option<String>,
    delta_keys_seen: Vec<String>,
    reasoning_fields: BTreeMap<String, ReasoningFieldStats>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    elapsed_ms: u128,
}

fn inspect_raw_response(raw: &str, streaming: bool) -> (
    usize,
    Option<String>,
    Vec<String>,
    BTreeMap<String, ReasoningFieldStats>,
) {
    let mut keys_seen: BTreeSet<String> = BTreeSet::new();
    let mut field_stats: BTreeMap<String, ReasoningFieldStats> = BTreeMap::new();
    let mut first_kind: Option<String> = None;
    let reasoning_keys = [
        "reasoning_content",
        "reasoning",
        "reasoning_text",
        "reasoning_details",
        "thinking",
    ];

    let mut inspect_obj = |obj: &serde_json::Map<String, Value>| {
        for k in obj.keys() {
            keys_seen.insert(k.clone());
        }
        for key in reasoning_keys {
            if let Some(v) = obj.get(key) {
                let entry = field_stats.entry(key.to_string()).or_default();
                match v {
                    Value::Null => entry.null_frames += 1,
                    Value::String(s) if s.is_empty() => entry.empty_string_frames += 1,
                    Value::String(_) => {
                        entry.non_empty_string_frames += 1;
                        if first_kind.is_none() {
                            first_kind = Some(key.to_string());
                        }
                    }
                    _ => {
                        entry.non_string_frames += 1;
                        if first_kind.is_none() {
                            first_kind = Some(key.to_string());
                        }
                    }
                }
            }
        }
        if first_kind.is_none() {
            if obj
                .get("content")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                first_kind = Some("content".to_string());
            } else if obj
                .get("tool_calls")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
            {
                first_kind = Some("tool_calls".to_string());
            }
        }
    };

    if streaming {
        let mut frames = 0usize;
        for payload in raw_response_frames(raw) {
            frames += 1;
            if let Ok(frame) = serde_json::from_str::<Value>(payload)
                && let Some(delta) = frame.pointer("/choices/0/delta").and_then(Value::as_object)
            {
                inspect_obj(delta);
            }
        }
        (
            frames,
            first_kind,
            keys_seen.into_iter().collect(),
            field_stats,
        )
    } else {
        if let Ok(val) = serde_json::from_str::<Value>(raw)
            && let Some(msg) = val.pointer("/choices/0/message").and_then(Value::as_object)
        {
            inspect_obj(msg);
        }
        (1, first_kind, keys_seen.into_iter().collect(), field_stats)
    }
}

async fn run_one_turn(
    provider: &LocalModelProvider,
    binding: &ProviderBinding,
    case: &DiagnosticCase,
    streaming: bool,
    native_options: BTreeMap<String, Value>,
) -> TurnRecord {
    let started = std::time::Instant::now();
    let (tx, _rx) = oneshot::channel();
    let req_id = EntityId::new();
    let request = InferenceRequest {
        request_id: req_id,
        agent_id: EntityId::new(),
        conversation_id: EntityId::new(),
        provider_binding: binding.clone(),
        priority: InferencePriority::Subject,
        epoch: ControllerEpoch(1),
        payload: InferencePayload {
            system_prompt: SYSTEM_PROMPT.to_string(),
            messages: case.messages.clone(),
            max_tokens: Some(1024),
            tools: synthetic_tools(),
            native_options: native_options.clone(),
        },
        result_tx: tx,
    };
    let chat_template_kwargs = native_options.get("chat_template_kwargs").cloned();
    let res = if streaming {
        let publisher = BoundedStreamPublisher::new(
            req_id,
            StreamIdentity {
                literal_content: true,
                direct_content: false,
                message_id: req_id.to_string(),
                part_id: "text/0".into(),
                stream_id: req_id,
                attempt_id: EntityId::new(),
            },
            None,
            None,
        );
        provider
            .stream(&request, &publisher)
            .await
            .map(|o| o.response)
    } else {
        provider.complete(&request).await
    };
    let elapsed_ms = started.elapsed().as_millis();

    match res {
        Ok(resp) => {
            let broker_reasoning = resp
                .reasoning
                .as_deref()
                .filter(|s| !s.trim().is_empty());
            let broker_reasoning_bytes = broker_reasoning.map(str::len);
            let subject_types_reasoning = extract_reasoning_from_raw_response(&resp.raw_response);
            let subject_types_reasoning_bytes = subject_types_reasoning.as_deref().map(str::len);
            let broker_vs_types_text_equal =
                broker_reasoning == subject_types_reasoning.as_deref();
            let broker_vs_types_mismatch = !broker_vs_types_text_equal;
            let content_has_think_open = resp.content.contains("<think>");
            let content_has_think_close = resp.content.contains("</think>");
            let (total_sse_frames, first_kind, delta_keys_seen, reasoning_fields) =
                inspect_raw_response(&resp.raw_response, streaming);
            TurnRecord {
                case_id: case.id.to_string(),
                archetype: case.archetype.to_string(),
                transport_mode: if streaming {
                    "stream_sse".into()
                } else {
                    "blocking_json".into()
                },
                chat_template_kwargs,
                prior_assistant_had_reasoning: case.prior_assistant_had_reasoning,
                ok: true,
                error: None,
                stop_reason: Some(resp.stop_reason),
                tool_calls_count: resp.tool_calls.len(),
                tool_call_names: resp.tool_calls.iter().map(|c| c.name.clone()).collect(),
                content_bytes: resp.content.len(),
                content_has_think_open,
                content_has_think_close,
                broker_reasoning_bytes,
                subject_types_reasoning_bytes,
                broker_vs_types_text_equal,
                broker_vs_types_mismatch,
                reasoning_empty: subject_types_reasoning_bytes.is_none(),
                total_sse_frames,
                first_non_role_delta_kind: first_kind,
                delta_keys_seen,
                reasoning_fields,
                prompt_tokens: resp.usage.as_ref().and_then(|u| u.input_tokens),
                completion_tokens: resp.usage.as_ref().and_then(|u| u.output_tokens),
                cached_tokens: resp.usage.as_ref().and_then(|u| u.cache_read_tokens),
                elapsed_ms,
            }
        }
        Err(err) => TurnRecord {
            case_id: case.id.to_string(),
            archetype: case.archetype.to_string(),
            transport_mode: if streaming {
                "stream_sse".into()
            } else {
                "blocking_json".into()
            },
            chat_template_kwargs,
            prior_assistant_had_reasoning: case.prior_assistant_had_reasoning,
            ok: false,
            error: Some(format!("{err:#}")),
            stop_reason: None,
            tool_calls_count: 0,
            tool_call_names: Vec::new(),
            content_bytes: 0,
            content_has_think_open: false,
            content_has_think_close: false,
            broker_reasoning_bytes: None,
            subject_types_reasoning_bytes: None,
            broker_vs_types_text_equal: true,
            broker_vs_types_mismatch: false,
            reasoning_empty: true,
            total_sse_frames: 0,
            first_non_role_delta_kind: None,
            delta_keys_seen: Vec::new(),
            reasoning_fields: BTreeMap::new(),
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: None,
            elapsed_ms,
        },
    }
}

#[tokio::test]
async fn live_empty_reasoning_diagnostic_audit() -> Result<()> {
    if std::env::var("SHENKO_EMPTY_REASONING_AUDIT_RUN").as_deref() != Ok("1") {
        return Ok(());
    }
    let base_url = std::env::var("SHENKO_LOCAL_MODEL_URL")
        .context("SHENKO_LOCAL_MODEL_URL must be set when SHENKO_EMPTY_REASONING_AUDIT_RUN=1")?;
    let model = std::env::var("SHENKO_LOCAL_MODEL")
        .context("SHENKO_LOCAL_MODEL must be set when SHENKO_EMPTY_REASONING_AUDIT_RUN=1")?;
    let out_path = std::env::var("SHENKO_EMPTY_REASONING_AUDIT_OUT").ok();

    let provider = LocalModelProvider::new(base_url.clone(), model.clone())
        .with_request_timeout_ms(120_000)?;
    let binding = provider.binding();
    let cases = primary_cases();

    // 1. Primary N=16 sample on Shenko's default streaming SSE wire.
    let mut primary_records = Vec::with_capacity(cases.len());
    for case in &cases {
        let rec = run_one_turn(&provider, &binding, case, true, BTreeMap::new()).await;
        println!(
            "[primary] {:38} ok={} stop={:?} calls={} r_bytes={:?} c_bytes={} think_tag=({},{}) first={:?} ms={}",
            rec.case_id,
            rec.ok,
            rec.stop_reason,
            rec.tool_calls_count,
            rec.subject_types_reasoning_bytes,
            rec.content_bytes,
            rec.content_has_think_open,
            rec.content_has_think_close,
            rec.first_non_role_delta_kind,
            rec.elapsed_ms,
        );
        primary_records.push(rec);
    }

    // 2. Small 4-turn non-streaming control probe (1 from each archetype).
    let probe_indices = [0usize, 6, 8, 12];
    let mut blocking_records = Vec::with_capacity(probe_indices.len());
    for &idx in &probe_indices {
        let rec = run_one_turn(&provider, &binding, &cases[idx], false, BTreeMap::new()).await;
        println!(
            "[blocking] {:37} ok={} stop={:?} calls={} r_bytes={:?} c_bytes={} think_tag=({},{}) ms={}",
            rec.case_id,
            rec.ok,
            rec.stop_reason,
            rec.tool_calls_count,
            rec.subject_types_reasoning_bytes,
            rec.content_bytes,
            rec.content_has_think_open,
            rec.content_has_think_close,
            rec.elapsed_ms,
        );
        blocking_records.push(rec);
    }

    // 3. Small 4-turn streaming control probe with explicit chat_template_kwargs.
    let mut explicit_thinking_opts = BTreeMap::new();
    explicit_thinking_opts.insert(
        "chat_template_kwargs".to_string(),
        json!({ "enable_thinking": true, "preserve_thinking": true }),
    );
    let mut explicit_records = Vec::with_capacity(probe_indices.len());
    for &idx in &probe_indices {
        let rec = run_one_turn(
            &provider,
            &binding,
            &cases[idx],
            true,
            explicit_thinking_opts.clone(),
        )
        .await;
        println!(
            "[explicit_ctk] {:33} ok={} stop={:?} calls={} r_bytes={:?} c_bytes={} think_tag=({},{}) err={:?} ms={}",
            rec.case_id,
            rec.ok,
            rec.stop_reason,
            rec.tool_calls_count,
            rec.subject_types_reasoning_bytes,
            rec.content_bytes,
            rec.content_has_think_open,
            rec.content_has_think_close,
            rec.error,
            rec.elapsed_ms,
        );
        explicit_records.push(rec);
    }

    let primary_ok = primary_records.iter().filter(|r| r.ok).count();
    let primary_empty = primary_records.iter().filter(|r| r.ok && r.reasoning_empty).count();
    let primary_think_in_content = primary_records
        .iter()
        .filter(|r| r.ok && (r.content_has_think_open || r.content_has_think_close))
        .count();
    let primary_mismatch = primary_records
        .iter()
        .filter(|r| r.ok && r.broker_vs_types_mismatch)
        .count();

    let report = json!({
        "schema_version": 1,
        "date": "2027-01-02",
        "item": "680 / P2-1",
        "pii_free": true,
        "model": model,
        "endpoint": base_url,
        "concurrency": 1,
        "primary_stream_sse_summary": {
            "total": primary_records.len(),
            "ok": primary_ok,
            "empty_reasoning_count": primary_empty,
            "empty_reasoning_rate": if primary_ok > 0 { primary_empty as f64 / primary_ok as f64 } else { 0.0 },
            "think_tag_in_content_count": primary_think_in_content,
            "broker_vs_types_mismatch_count": primary_mismatch,
        },
        "primary_stream_sse_turns": primary_records,
        "blocking_control_turns": blocking_records,
        "explicit_chat_template_kwargs_turns": explicit_records,
    });

    if let Some(path) = out_path {
        std::fs::write(&path, serde_json::to_string_pretty(&report)?)?;
        println!("wrote diagnostic report to {path}");
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(())
}
