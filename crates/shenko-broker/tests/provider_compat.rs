//! Cross-provider `pi-ai`-inspired compatibility & protocol normalization tests.
//!
//! Covers request projection, message normalization, protocol families,
//! capability honesty (§13.6 / §13.7), reasoning-only blocking & streaming
//! preservation (#409), finish_reason semantics, and raw HTTP error passthrough.
//! Uses in-process fixtures and local TCP HTTP/SSE responders; no external
//! network or real model account is contacted.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use serde_json::json;
use shenko_broker::{
    AnthropicEffort, AnthropicMessagesCompat, AnthropicProvider, ApiProtocol,
    BackendCapabilitySnapshot, BackendFamily, BoundedStreamPublisher, Broker, BrokeredCall,
    CapacityProvenance, ChatTemplateKwargValue, ChatTemplateVar, CompatProvenance, CompatSetting,
    DeclarationSource, DeclaredCapability, InferenceMessage, InferencePart, InferencePayload,
    InferencePriority, InferenceRequest, InferenceStatus, LocalModelProvider,
    MessageOrigin, NativeBackendProvider, NormalizedMessage, NormalizedPart, NormalizedStopReason,
    NormalizedTranscript, OpenAiCompletionsCompat, OpenAiEffort, OpenAiResponsesCompat,
    ProviderAdapter, ProviderBinding, ProviderCompat, ProviderEffort, ProviderHttpError,
    ProviderProfile, ProviderRejection, ProviderRuntime, PublicStreamSink, PublicTextChunk,
    ReasoningRequestOptions, RequestPurpose, ResolvedProviderCompat, ResourceDomain,
    ResourceDomainIdentity, RuntimeErrorReport, RuntimeErrorSink, SessionAffinityFormat, SseFrame,
    StreamBatch, StreamEvent, StreamIdentity, StreamJournalSink, StreamParseError, StreamSinkError,
    TerminationEvidence, TerminationKind, ThinkingBudgets, ThinkingFormat, ThinkingLevel,
    ThinkingTokenBudgetField, TranscriptTransformOptions, TransportKind, WireErrorCode,
    native_backends, parse_response, parse_stream_frame, project_transcript,
    resolve_declared_effort, resolve_provider_compat, transform_transcript,
};
use shenko_types::ids::{ControllerEpoch, EntityId};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn sample_payload() -> InferencePayload {
    InferencePayload {
        system_prompt: "You are Shenko.".into(),
        messages: vec![InferenceMessage::text("user", "Inspect status.")],
        max_tokens: Some(4096),
        tools: vec![json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file",
                "parameters": { "type": "object", "properties": {} }
            }
        })],
        native_options: BTreeMap::new(),
    }
}

fn make_request(binding: ProviderBinding, payload: InferencePayload) -> InferenceRequest {
    let (result_tx, _) = tokio::sync::oneshot::channel();
    InferenceRequest {
        request_id: EntityId::new(),
        agent_id: EntityId::new(),
        conversation_id: EntityId::new(),
        provider_binding: binding,
        priority: InferencePriority::Subject,
        epoch: ControllerEpoch(1),
        payload,
        result_tx,
    }
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> String {
    let mut received = Vec::new();
    loop {
        let mut chunk = [0_u8; 2048];
        let size = stream.read(&mut chunk).await.unwrap();
        if size == 0 {
            break;
        }
        received.extend_from_slice(&chunk[..size]);
        if let Some(end) = received.windows(4).position(|part| part == b"\r\n\r\n") {
            let headers = std::str::from_utf8(&received[..end]).unwrap();
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            if received.len() >= end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&received).into_owned()
}

async fn spawn_one_shot_http(raw_http_response: String) -> (String, tokio::task::JoinHandle<String>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let req = read_http_request(&mut stream).await;
        stream.write_all(raw_http_response.as_bytes()).await.unwrap();
        let _ = stream.shutdown().await;
        req
    });
    (base_url, server)
}

#[derive(Default)]
struct RecordingStreamSinks {
    journal_events: Mutex<Vec<StreamEvent>>,
    public_chunks: Mutex<Vec<PublicTextChunk>>,
}

impl StreamJournalSink for RecordingStreamSinks {
    fn open_stream(&self, _: EntityId, _: &ProviderBinding) -> Result<(), StreamSinkError> {
        Ok(())
    }
    fn append_batch(&self, _: EntityId, batch: &StreamBatch) -> Result<(), StreamSinkError> {
        self.journal_events
            .lock()
            .unwrap()
            .extend(batch.events.iter().cloned());
        Ok(())
    }
    fn append_terminal(&self, _: EntityId, _: &TerminationEvidence) -> Result<(), StreamSinkError> {
        Ok(())
    }
    fn close_stream(&self, _: EntityId) -> Result<(), StreamSinkError> {
        Ok(())
    }
}

impl PublicStreamSink for RecordingStreamSinks {
    fn publish_text(&self, chunk: &PublicTextChunk) -> Result<(), StreamSinkError> {
        self.public_chunks.lock().unwrap().push(chunk.clone());
        Ok(())
    }
    fn publish_terminal(&self, _: EntityId, _: &TerminationEvidence) -> Result<(), StreamSinkError> {
        Ok(())
    }
}

#[derive(Default)]
struct RecordingErrorSink {
    reports: Mutex<Vec<RuntimeErrorReport>>,
}

impl RuntimeErrorSink for RecordingErrorSink {
    fn journal_runtime_error(&self, report: &RuntimeErrorReport) -> anyhow::Result<()> {
        self.reports.lock().unwrap().push(report.clone());
        Ok(())
    }
}

#[test]
fn openai_compat_thinking_formats_and_budget_fields_project_cleanly() {
    let mut payload = sample_payload();
    payload
        .native_options
        .insert("cache_salt".into(), json!("ctx-42"));

    let high_reasoning = ReasoningRequestOptions {
        reasoning_level: Some(ThinkingLevel::High),
        thinking_budgets: ThinkingBudgets::default(), // high = 16384 -> clamped to 4096-1024 = 3072
        explicit_thinking_budget: None,
        session_id: Some("sess-9".into()),
    };

    // 1. Official OpenAI Completions: developer role, max_completion_tokens, store: false, reasoning_effort.
    let openai_profile = native_backends::vllm("https://api.openai.com", "o4-mini", "dom.openai")
        .with_compat(ProviderCompat::OpenAiCompletions(
            OpenAiCompletionsCompat::openai_official(),
        ));
    let openai_proj = ProviderAdapter::for_profile(&openai_profile)
        .project_request_with_options(&payload, "o4-mini", true, &high_reasoning)
        .unwrap();
    assert_eq!(openai_proj.body["messages"][0]["role"], "developer");
    assert_eq!(openai_proj.body["max_completion_tokens"], 4096);
    assert!(openai_proj.body.get("max_tokens").is_none());
    assert_eq!(openai_proj.body["store"], false);
    assert_eq!(openai_proj.body["reasoning_effort"], "high");
    assert_eq!(openai_proj.body["stream"], true);
    assert_eq!(openai_proj.body["stream_options"]["include_usage"], true);
    assert_eq!(openai_proj.body["tools"].as_array().unwrap().len(), 1);
    assert_eq!(openai_proj.body["cache_salt"], "ctx-42");

    // 2. vLLM: max_tokens, system role, thinking_token_budget clamped to leave MIN_ANSWER_TOKENS, priority.
    let mut vllm_compat = OpenAiCompletionsCompat::vllm();
    vllm_compat.vllm_priority = Some(-2);
    vllm_compat.supports_usage_in_streaming = Some(false);
    let vllm_profile = native_backends::vllm("http://127.0.0.1:8000", "qwen3-32b", "dom.vllm")
        .with_compat(ProviderCompat::OpenAiCompletions(vllm_compat));
    let vllm_proj = ProviderAdapter::for_profile(&vllm_profile)
        .project_request_with_options(&payload, "qwen3-32b", true, &high_reasoning)
        .unwrap();
    assert_eq!(vllm_proj.body["messages"][0]["role"], "system");
    assert_eq!(vllm_proj.body["max_tokens"], 4096);
    assert!(vllm_proj.body.get("store").is_none());
    assert_eq!(vllm_proj.body["thinking_token_budget"], 3072);
    assert_eq!(vllm_proj.body["priority"], -2);
    assert_eq!(vllm_proj.body["stream"], true);
    assert!(vllm_proj.body.get("stream_options").is_none());

    // 3. Qwen/SGLang (`enable_thinking` + `thinking_budget`) and QwenChatTemplate (`chat_template_kwargs`).
    let qwen_profile = native_backends::vllm("http://127.0.0.1:30000", "qwen3", "dom.sglang")
        .with_compat(ProviderCompat::OpenAiCompletions(OpenAiCompletionsCompat::qwen()));
    let qwen_proj = ProviderAdapter::for_profile(&qwen_profile)
        .project_request_with_options(&payload, "qwen3", false, &high_reasoning)
        .unwrap();
    assert_eq!(qwen_proj.body["enable_thinking"], true);
    assert_eq!(qwen_proj.body["thinking_budget"], 3072);
    assert!(qwen_proj.body.get("reasoning_effort").is_none());

    let qwen_ct_profile = native_backends::vllm("http://127.0.0.1:30000", "qwen3", "dom.sglang")
        .with_compat(ProviderCompat::OpenAiCompletions(
            OpenAiCompletionsCompat::qwen_chat_template(),
        ));
    let qwen_ct_proj = ProviderAdapter::for_profile(&qwen_ct_profile)
        .project_request_with_options(&payload, "qwen3", false, &high_reasoning)
        .unwrap();
    assert_eq!(
        qwen_ct_proj.body["chat_template_kwargs"],
        json!({ "enable_thinking": true, "preserve_thinking": true })
    );
    assert_eq!(qwen_ct_proj.body["thinking_budget"], 3072);

    // 4. llama.cpp (`thinking_budget_tokens`) + custom `chat-template` $var expansion.
    let mut llama_compat = OpenAiCompletionsCompat::llama_cpp();
    llama_compat.thinking_format = Some(ThinkingFormat::ChatTemplate);
    llama_compat.chat_template_kwargs = BTreeMap::from([
        (
            "enable_thinking".into(),
            ChatTemplateKwargValue::Var {
                var: ChatTemplateVar::ThinkingEnabled,
                omit_when_off: false,
            },
        ),
        (
            "reasoning_effort".into(),
            ChatTemplateKwargValue::Var {
                var: ChatTemplateVar::ThinkingEffort,
                omit_when_off: true,
            },
        ),
        (
            "budget".into(),
            ChatTemplateKwargValue::Var {
                var: ChatTemplateVar::ThinkingBudget,
                omit_when_off: true,
            },
        ),
    ]);
    let llama_profile = native_backends::vllm("http://127.0.0.1:8080", "local-gguf", "dom.llama")
        .with_compat(ProviderCompat::OpenAiCompletions(llama_compat));
    let llama_on = ProviderAdapter::for_profile(&llama_profile)
        .project_request_with_options(&payload, "local-gguf", false, &high_reasoning)
        .unwrap();
    assert_eq!(llama_on.body["thinking_budget_tokens"], 3072);
    assert_eq!(
        llama_on.body["chat_template_kwargs"],
        json!({ "enable_thinking": true, "reasoning_effort": "high", "budget": 3072 })
    );
    let off_reasoning = ReasoningRequestOptions {
        reasoning_level: Some(ThinkingLevel::Off),
        ..ReasoningRequestOptions::default()
    };
    let llama_off = ProviderAdapter::for_profile(&llama_profile)
        .project_request_with_options(&payload, "local-gguf", false, &off_reasoning)
        .unwrap();
    assert_eq!(
        llama_off.body["chat_template_kwargs"],
        json!({ "enable_thinking": false })
    );
    assert!(llama_off.body.get("thinking_budget_tokens").is_none());

    // 5. DeepSeek + OpenRouter + Together + z.ai + StringThinking.
    let deepseek_profile =
        native_backends::vllm("https://api.deepseek.com", "deepseek-reasoner", "dom.ds")
            .with_compat(ProviderCompat::OpenAiCompletions(
                OpenAiCompletionsCompat::deepseek(),
            ));
    let ds_payload = InferencePayload {
        messages: vec![
            InferenceMessage::text("user", "first"),
            InferenceMessage::text("assistant", "reply without reasoning"),
            InferenceMessage::text("user", "second"),
        ],
        ..payload.clone()
    };
    let ds_proj = ProviderAdapter::for_profile(&deepseek_profile)
        .project_request_with_options(&ds_payload, "deepseek-reasoner", false, &high_reasoning)
        .unwrap();
    assert_eq!(ds_proj.body["thinking"], json!({ "type": "enabled" }));
    assert_eq!(ds_proj.body["messages"][2]["reasoning_content"], "");

    let openrouter_profile = native_backends::vllm(
        "https://openrouter.ai/api",
        "anthropic/claude-sonnet-4",
        "dom.or",
    );
    let or_proj = ProviderAdapter::for_profile(&openrouter_profile)
        .project_request_with_options(&payload, "anthropic/claude-sonnet-4", false, &high_reasoning)
        .unwrap();
    assert_eq!(or_proj.body["reasoning"], json!({ "effort": "high" }));
    assert!(
        or_proj
            .extra_headers
            .contains(&("x-session-id".into(), "sess-9".into()))
    );

    let zai_profile = native_backends::vllm("https://api.z.ai/api/paas", "glm-4.7", "dom.zai")
        .with_compat(ProviderCompat::OpenAiCompletions(OpenAiCompletionsCompat {
            thinking_format: Some(ThinkingFormat::Zai),
            zai_tool_stream: Some(true),
            ..OpenAiCompletionsCompat::default()
        }));
    let zai_proj = ProviderAdapter::for_profile(&zai_profile)
        .project_request_with_options(&payload, "glm-4.7", false, &high_reasoning)
        .unwrap();
    assert_eq!(
        zai_proj.body["thinking"],
        json!({ "type": "enabled", "clear_thinking": false })
    );
    assert_eq!(zai_proj.body["tool_stream"], true);

    let together_profile =
        native_backends::vllm("https://api.together.xyz", "deepseek-r1", "dom.together");
    let together_proj = ProviderAdapter::for_profile(&together_profile)
        .project_request_with_options(&payload, "deepseek-r1", false, &high_reasoning)
        .unwrap();
    assert_eq!(together_proj.body["reasoning"], json!({ "enabled": true }));

    let str_thinking_profile =
        native_backends::vllm("http://127.0.0.1:9000", "custom-model", "dom.str").with_compat(
            ProviderCompat::OpenAiCompletions(OpenAiCompletionsCompat {
                thinking_format: Some(ThinkingFormat::StringThinking),
                ..OpenAiCompletionsCompat::default()
            }),
        );
    let str_proj = ProviderAdapter::for_profile(&str_thinking_profile)
        .project_request_with_options(&payload, "custom-model", false, &high_reasoning)
        .unwrap();
    assert_eq!(str_proj.body["thinking"], "high");

    // 6. Decision 0011 §1: `native_options` MUST NOT overwrite compat-projected
    //    fields (`store`, `stream_options`, `priority`) — collisions fail closed.
    for (profile, stream, key, value) in [
        (&openai_profile, true, "stream_options", json!({"include_usage": false})),
        (&openai_profile, true, "store", json!(true)),
        (&vllm_profile, true, "priority", json!(99)),
    ] {
        let mut colliding = payload.clone();
        colliding.native_options.insert(key.into(), value);
        let err = ProviderAdapter::for_profile(profile)
            .project_request_with_options(&colliding, "m", stream, &high_reasoning)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<shenko_broker::ProviderWireError>()
                .unwrap()
                .code(),
            WireErrorCode::ReservedNativeOption,
            "colliding native_option `{key}` must fail closed as ReservedNativeOption"
        );
    }
}

#[test]
fn cross_provider_message_normalization_and_protocol_families() {
    let long_responses_id = format!("call_123|rs_{}+bad/chars=end", "x".repeat(80));
    let transcript = NormalizedTranscript {
        system_prompt: "Base system.".into(),
        messages: vec![
            NormalizedMessage::text("user", "Run two tools."),
            NormalizedMessage::text("system", "Mid-convo update."),
            NormalizedMessage {
                role: "assistant".into(),
                parts: vec![
                    NormalizedPart::Thinking {
                        text: "deliberate".into(),
                        signature: Some("opaque-anthropic-sig".into()),
                        reasoning_details: Some(vec![json!({ "type": "reasoning.encrypted", "data": "abc" })]),
                    },
                    NormalizedPart::ToolCall {
                        id: long_responses_id.clone(),
                        name: "read_file".into(),
                        arguments: json!({ "path": "README.md" }),
                    },
                    NormalizedPart::ToolCall {
                        id: "orphan_call_2".into(),
                        name: "list_dir".into(),
                        arguments: json!({}),
                    },
                ],
                reasoning_content: None,
                origin: Some(MessageOrigin {
                    protocol: ApiProtocol::AnthropicMessages,
                    endpoint_origin: "https://api.anthropic.com".into(),
                    model_id: "claude-opus-5-5".into(),
                }),
            },
            NormalizedMessage {
                role: "tool".into(),
                parts: vec![NormalizedPart::ToolResult {
                    tool_call_id: long_responses_id.clone(),
                    tool_name: Some("read_file".into()),
                    content: vec![
                        NormalizedPart::text("err output"),
                        NormalizedPart::image("image/png", Arc::from([1u8, 2, 3])),
                    ],
                    is_error: true,
                }],
                reasoning_content: None,
                origin: None,
            },
            NormalizedMessage {
                role: "user".into(),
                parts: vec![
                    NormalizedPart::text("Now look at this screenshot."),
                    NormalizedPart::image("image/png", Arc::from([9u8, 8, 7])),
                ],
                reasoning_content: None,
                origin: None,
            },
        ],
        max_tokens: Some(2048),
        tools: Vec::new(),
        native_options: BTreeMap::from([("previous_response_id".into(), json!("resp_prev_1"))]),
    };

    // 1. OpenAI Completions with strict cross-provider compat:
    //    folds mid-convo system, strips foreign thinking signature & converts thinking to text,
    //    truncates pipe ID <= 40 chars, synthesizes orphan tool result, enforces tool result name,
    //    bridges assistant before user, keeps images when vision_supported is None, downgrades only on Some(false).
    let compat_oai = ResolvedProviderCompat::OpenAiCompletions(
        resolve_provider_compat(
            &native_backends::vllm("http://127.0.0.1:8000", "m", "d").with_compat(
                ProviderCompat::OpenAiCompletions(OpenAiCompletionsCompat {
                    requires_tool_result_name: Some(true),
                    requires_assistant_after_tool_result: Some(true),
                    requires_thinking_as_text: Some(true),
                    ..OpenAiCompletionsCompat::default()
                }),
            ),
        )
        .try_into_openai()
        .unwrap(),
    );
    let target_origin = MessageOrigin {
        protocol: ApiProtocol::OpenAiCompletions,
        endpoint_origin: "http://127.0.0.1:8000".into(),
        model_id: "m".into(),
    };
    let transformed_unknown_vision = transform_transcript(
        &transcript,
        &compat_oai,
        &TranscriptTransformOptions {
            target_origin: Some(target_origin.clone()),
            vision_supported: None,
            reasoning_enabled: false,
            synthesize_orphaned_tool_results: true,
        },
    );
    assert!(transformed_unknown_vision.system_prompt.contains("Mid-convo update."));
    // Vision unknown (`None`) NEVER drops images.
    assert!(
        transformed_unknown_vision
            .messages
            .last()
            .unwrap()
            .parts
            .iter()
            .any(NormalizedPart::is_visual)
    );

    let projected_oai = project_transcript(
        &native_backends::vllm("http://127.0.0.1:8000", "m", "d"),
        &compat_oai,
        &transcript,
        "m",
        false,
        &ReasoningRequestOptions::default(),
        &TranscriptTransformOptions {
            target_origin: Some(target_origin),
            vision_supported: Some(false),
            reasoning_enabled: false,
            synthesize_orphaned_tool_results: true,
        },
    )
    .unwrap();
    let msgs = projected_oai.body["messages"].as_array().unwrap();
    // [0]=system (folded), [1]=user, [2]=assistant (thinking->text, 2 tool_calls),
    // [3]=tool (read_file with name), [4]=tool (synthesized orphan list_dir),
    // [5]=assistant bridge, [6]=user (image downgraded because vision_supported=Some(false)).
    assert_eq!(msgs[0]["role"], "system");
    assert_eq!(msgs[2]["role"], "assistant");
    assert_eq!(msgs[2]["content"], "deliberate");
    assert!(msgs[2].get("reasoning_details").is_none());
    let tc0_id = msgs[2]["tool_calls"][0]["id"].as_str().unwrap();
    assert!(tc0_id.len() <= 40 && !tc0_id.contains('|'));
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[3]["tool_call_id"], tc0_id);
    assert_eq!(msgs[3]["name"], "read_file");
    assert_eq!(msgs[4]["role"], "tool");
    assert_eq!(msgs[4]["tool_call_id"], "orphan_call_2");
    assert_eq!(msgs[4]["name"], "list_dir");
    assert_eq!(msgs[5]["role"], "assistant");
    assert_eq!(msgs[6]["role"], "user");
    assert!(msgs[6]["content"].as_str().unwrap().contains("image omitted"));

    // 2. Anthropic Messages splits images out of error tool results (#10794).
    let anthropic_profile = AnthropicProvider::new("key".into()).profile().clone();
    let anthropic_compat = resolve_provider_compat(&anthropic_profile);
    let mut anthropic_transcript = transcript.clone();
    anthropic_transcript.native_options.clear();
    let anthropic_proj = project_transcript(
        &anthropic_profile,
        &anthropic_compat,
        &anthropic_transcript,
        "claude-opus-5-5",
        false,
        &ReasoningRequestOptions::default(),
        &TranscriptTransformOptions {
            synthesize_orphaned_tool_results: true,
            ..TranscriptTransformOptions::default()
        },
    )
    .unwrap();
    let tr_msg = &anthropic_proj.body["messages"][2];
    let tr_blocks = tr_msg["content"].as_array().unwrap();
    assert_eq!(tr_blocks[0]["type"], "tool_result");
    assert_eq!(tr_blocks[0]["is_error"], true);
    assert!(
        tr_blocks
            .iter()
            .any(|b| b["type"] == "image" && b["source"]["media_type"] == "image/png"),
        "error tool result images must be split into sibling user blocks"
    );

    // 3. OpenAI Responses projection + response & SSE parsing (preserving previous_response_id & handle).
    let responses_profile = native_backends::ninfer("http://127.0.0.1:8080", "qwen3", "dom.ninfer")
        .with_api_protocol(ApiProtocol::OpenAiResponses)
        .with_compat(ProviderCompat::OpenAiResponses(OpenAiResponsesCompat {
            session_affinity_format: Some(SessionAffinityFormat::OpenAi),
            ..OpenAiResponsesCompat::default()
        }));
    let resp_proj = ProviderAdapter::for_profile(&responses_profile)
        .project_request(&sample_payload_with_prev_response(), "qwen3", false)
        .unwrap();
    assert_eq!(resp_proj.endpoint_path, "/v1/responses");
    assert_eq!(resp_proj.body["instructions"], "You are Shenko.");
    assert_eq!(resp_proj.body["previous_response_id"], "resp_prev_1");
    assert_eq!(resp_proj.body["max_output_tokens"], 4096);

    let parsed_resp = parse_response(
        ApiProtocol::OpenAiResponses,
        json!({
            "id": "resp_handle_99",
            "model": "qwen3",
            "status": "completed",
            "output": [
                { "type": "reasoning", "summary": [{ "type": "summary_text", "text": "chain" }] },
                { "type": "message", "content": [{ "type": "output_text", "text": "done" }] }
            ],
            "usage": { "input_tokens": 50, "output_tokens": 12, "input_tokens_details": { "cached_tokens": 30 } }
        })
        .to_string(),
        None,
        Vec::new(),
    )
    .unwrap();
    assert_eq!(parsed_resp.provider_response_id.as_deref(), Some("resp_handle_99"));
    assert_eq!(parsed_resp.response.content, "done");
    assert_eq!(parsed_resp.response.reasoning.as_deref(), Some("chain"));
    assert_eq!(parsed_resp.normalized_stop_reason, NormalizedStopReason::Stop);
    assert_eq!(parsed_resp.response.usage.as_ref().unwrap().cache_read_tokens, Some(30));

    // 4. Google Generative AI projection + response & SSE parsing.
    let google_profile = native_backends::vllm(
        "https://generativelanguage.googleapis.com",
        "gemini-2.5-pro",
        "dom.google",
    )
    .with_api_protocol(ApiProtocol::GoogleGenerativeAi);
    let g_proj = ProviderAdapter::for_profile(&google_profile)
        .project_request_with_options(
            &sample_payload(),
            "gemini-2.5-pro",
            true,
            &ReasoningRequestOptions {
                reasoning_level: Some(ThinkingLevel::Medium),
                ..ReasoningRequestOptions::default()
            },
        )
        .unwrap();
    assert_eq!(
        g_proj.endpoint_path,
        "/v1beta/models/gemini-2.5-pro:streamGenerateContent?alt=sse"
    );
    assert_eq!(g_proj.body["generationConfig"]["maxOutputTokens"], 4096);
    assert_eq!(
        g_proj.body["generationConfig"]["thinkingConfig"]["thinkingBudget"],
        8192
    );
    let g_events = parse_stream_frame(
        ApiProtocol::GoogleGenerativeAi,
        &SseFrame {
            event: None,
            data: json!({
                "candidates": [{
                    "content": { "parts": [{ "thought": true, "text": "think" }, { "text": "ans" }] },
                    "finishReason": "STOP"
                }],
                "usageMetadata": { "promptTokenCount": 40, "candidatesTokenCount": 10, "cachedContentTokenCount": 25 }
            })
            .to_string(),
        },
    )
    .unwrap();
    assert!(g_events.iter().any(|e| matches!(e, StreamEvent::ReasoningDelta { text } if text == "think")));
    assert!(g_events.iter().any(|e| matches!(e, StreamEvent::TextDelta { text } if text == "ans")));
    assert!(g_events.iter().any(|e| matches!(e, StreamEvent::MessageStop { stop_reason } if stop_reason == "STOP")));
}

fn sample_payload_with_prev_response() -> InferencePayload {
    let mut payload = sample_payload();
    payload
        .native_options
        .insert("previous_response_id".into(), json!("resp_prev_1"));
    payload
}

trait TryIntoOpenAiCompat {
    fn try_into_openai(self) -> Option<shenko_broker::ResolvedOpenAiCompletionsCompat>;
}

impl TryIntoOpenAiCompat for shenko_broker::ResolvedProviderCompat {
    fn try_into_openai(self) -> Option<shenko_broker::ResolvedOpenAiCompletionsCompat> {
        match self {
            Self::OpenAiCompletions(c) => Some(c),
            _ => None,
        }
    }
}

#[test]
fn anthropic_versioned_rules_and_compat_preserve_strict_refusal() {
    // 2026-10-21 forbids temperature/top_p/top_k, assistant direct document, user citations.
    let current = AnthropicProvider::new("key".into()).with_compat(AnthropicMessagesCompat {
        force_adaptive_thinking: Some(true),
        ..AnthropicMessagesCompat::default()
    });
    // Decision 0011 §1: compat-configured Anthropic providers seal as Profile and
    // must reject legacy `ProviderBinding::Anthropic` requests.
    assert!(matches!(current.binding(), ProviderBinding::Profile { .. }));
    let legacy_anthropic_binding = AnthropicProvider::new("key".into()).binding();
    assert!(matches!(
        legacy_anthropic_binding,
        ProviderBinding::Anthropic { .. }
    ));
    let mismatch_err = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(current.complete(&make_request(legacy_anthropic_binding, sample_payload())))
        .unwrap_err();
    assert_eq!(
        mismatch_err
            .downcast_ref::<shenko_broker::ProviderWireError>()
            .unwrap()
            .code(),
        WireErrorCode::ProviderBindingMismatch,
        "compat-configured AnthropicProvider must reject legacy ProviderBinding::Anthropic"
    );
    let mut bad_sampling = sample_payload();
    bad_sampling
        .native_options
        .insert("temperature".into(), json!(0.2));
    let err = ProviderAdapter::for_profile(current.profile())
        .project_request(&bad_sampling, "claude-opus-5-5", false)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<shenko_broker::ProviderWireError>()
            .unwrap()
            .code(),
        WireErrorCode::ForbiddenSampling
    );

    let mut bad_doc = sample_payload();
    bad_doc.messages.push(InferenceMessage {
        role: "assistant".into(),
        parts: vec![InferencePart::Document {
            source: "doc".into(),
            media_type: Some("text/plain".into()),
            title: None,
            citations_enabled: false,
        }],
    });
    let err = ProviderAdapter::for_profile(current.profile())
        .project_request(&bad_doc, "claude-opus-5-5", false)
        .unwrap_err();
    assert_eq!(
        err.downcast_ref::<shenko_broker::ProviderWireError>()
            .unwrap()
            .code(),
        WireErrorCode::MessageRuleViolation
    );

    // Adaptive thinking emits `thinking: { type: "adaptive" }` + `output_config.effort`.
    let adaptive = ProviderAdapter::for_profile(current.profile())
        .project_request_with_options(
            &sample_payload(),
            "claude-opus-5-5",
            false,
            &ReasoningRequestOptions {
                reasoning_level: Some(ThinkingLevel::High),
                ..ReasoningRequestOptions::default()
            },
        )
        .unwrap();
    assert_eq!(adaptive.body["thinking"], json!({ "type": "adaptive" }));
    assert_eq!(adaptive.body["output_config"]["effort"], "high");

    // Older 2023-06-01 binding still permits temperature verbatim.
    let mut legacy_profile = current.profile().clone();
    legacy_profile.api_version = Some("2023-06-01".into());
    legacy_profile.sampling.forbidden.clear();
    let legacy_proj = ProviderAdapter::for_profile(&legacy_profile)
        .project_request(&bad_sampling, "claude-3-5-sonnet", false)
        .unwrap();
    assert_eq!(legacy_proj.body["temperature"], 0.2);

    // Effort resolution & conflict checks across Anthropic and declared OpenAI-compat.
    let mut opts = BTreeMap::new();
    let anth_effort = ProviderEffort::AnthropicMessages {
        level: AnthropicEffort::XHigh,
    };
    anth_effort.apply(&mut opts).unwrap();
    assert!(anth_effort.matches_native_options(&opts));
    assert!(
        ProviderEffort::AnthropicMessages {
            level: AnthropicEffort::Low
        }
        .apply(&mut opts)
        .is_err()
    );

    let mut ds_opts = BTreeMap::new();
    let ds_effort = ProviderEffort::OpenAiCompletions {
        format: ThinkingFormat::DeepSeek,
        level: OpenAiEffort::High,
    };
    ds_effort.apply(&mut ds_opts).unwrap();
    assert_eq!(ds_opts["thinking"]["type"], "enabled");
    assert_eq!(ds_opts["reasoning_effort"], "high");
    assert!(ds_effort.matches_native_options(&ds_opts));
}

#[test]
fn capability_honesty_keeps_heuristic_compat_unprobed_and_isolated() {
    // Unprobed URL heuristic stamps every setting as HeuristicDefault and NEVER
    // promotes any setting into DeclaredCapability::Available or Probe.
    let unprobed_deepseek =
        native_backends::vllm("https://api.deepseek.com", "deepseek-reasoner", "dom.ds");
    let resolved = resolve_provider_compat(&unprobed_deepseek)
        .try_into_openai()
        .unwrap();
    assert_eq!(resolved.thinking_format.value, ThinkingFormat::DeepSeek);
    assert_eq!(
        resolved.thinking_format.provenance,
        CompatProvenance::HeuristicDefault
    );
    assert!(resolved.requires_reasoning_content_on_assistant_messages.value);
    assert_eq!(
        resolved
            .requires_reasoning_content_on_assistant_messages
            .provenance,
        CompatProvenance::HeuristicDefault
    );
    assert!(!resolved.has_probed_evidence());
    assert_eq!(
        resolved.supports_usage_in_streaming.as_declared_capability(),
        DeclaredCapability::UNDECLARED
    );
    assert_eq!(
        CompatSetting::heuristic(true).as_declared_capability(),
        DeclaredCapability::UNDECLARED
    );
    assert_eq!(
        CompatSetting::declared(true).as_declared_capability().source,
        DeclarationSource::ProviderImplementation
    );
    assert_eq!(
        CompatSetting::probed(true).as_declared_capability().source,
        DeclarationSource::Probe
    );

    // Heuristic defaults NEVER authorize effort resolution (§13.6 / §13.7).
    assert!(resolve_declared_effort(&unprobed_deepseek, "high").is_none());

    // A declared preset that explicitly disables `reasoning_effort` (like
    // `OpenAiCompletionsCompat::deepseek()`) or boolean-only `qwen_chat_template()`
    // must NOT falsely resolve named effort levels either.
    let deepseek_no_effort = unprobed_deepseek
        .clone()
        .with_compat(ProviderCompat::OpenAiCompletions(
            OpenAiCompletionsCompat::deepseek(),
        ));
    assert!(resolve_declared_effort(&deepseek_no_effort, "high").is_none());
    let qwen_ct_no_effort = unprobed_deepseek
        .clone()
        .with_compat(ProviderCompat::OpenAiCompletions(
            OpenAiCompletionsCompat::qwen_chat_template(),
        ));
    assert!(resolve_declared_effort(&qwen_ct_no_effort, "high").is_none());

    // Only explicit `Declared` compat with effort support authorizes effort
    // mapping, and keeps non-overridden fields at `HeuristicDefault`.
    let declared_ds = unprobed_deepseek.clone().with_compat(ProviderCompat::OpenAiCompletions(
        OpenAiCompletionsCompat {
            thinking_format: Some(ThinkingFormat::DeepSeek),
            supports_reasoning_effort: Some(true),
            ..OpenAiCompletionsCompat::default()
        },
    ));
    let resolved_declared = resolve_provider_compat(&declared_ds)
        .try_into_openai()
        .unwrap();
    assert_eq!(
        resolved_declared.thinking_format.provenance,
        CompatProvenance::Declared
    );
    assert_eq!(
        resolved_declared.supports_store.provenance,
        CompatProvenance::HeuristicDefault
    );
    assert_eq!(
        resolve_declared_effort(&declared_ds, "high"),
        Some(ProviderEffort::OpenAiCompletions {
            format: ThinkingFormat::DeepSeek,
            level: OpenAiEffort::High,
        })
    );

    // A live probe snapshot upgrades ONLY probe-evidenced fields to `Probed`.
    let snapshot = BackendCapabilitySnapshot {
        capability_id: "probe/1".into(),
        provider_implementation_digest: "fixture".into(),
        backend_family: BackendFamily::Vllm,
        backend_build: None,
        transport: TransportKind::HttpJson,
        configuration_digest: None,
        engine_incarnation: None,
        model_fingerprint: None,
        tokenizer_fingerprint: None,
        template_fingerprint: None,
        toolset_digest: None,
        operations: Vec::new(),
        capacities: Vec::new(),
        raw_evidence: vec![json!({
            "compat": { "thinking_token_budget_field": "thinking_token_budget" }
        })],
    };
    let probed = resolved_declared.apply_probe(&snapshot);
    assert!(probed.has_probed_evidence());
    assert_eq!(
        probed.thinking_token_budget_field,
        CompatSetting::probed(Some(ThinkingTokenBudgetField::ThinkingTokenBudget))
    );
    assert_eq!(probed.supports_store.provenance, CompatProvenance::HeuristicDefault);

    // Seal identity distinguishes compat overrides while historical profiles omit them.
    assert!(!unprobed_deepseek.matches_except_model(&declared_ds));
    let historical_json = serde_json::to_value(&unprobed_deepseek).unwrap();
    assert!(historical_json.get("api_protocol").is_none());
    assert!(historical_json.get("compat").is_none());
    let decoded: ProviderProfile = serde_json::from_value(historical_json).unwrap();
    assert_eq!(decoded, unprobed_deepseek);
}

#[tokio::test]
async fn native_and_local_providers_preserve_reasoning_only_answers_blocking_and_streaming() {
    // 1. NativeBackendProvider (vLLM) blocking reasoning-only response (#409)
    //    with duplicate `reasoning_content` + `reasoning` fields (must NOT duplicate).
    let blocking_body = json!({
        "id": "chatcmpl-vllm-1",
        "choices": [{
            "message": {
                "role": "assistant",
                "content": null,
                "reasoning_content": "vLLM 推理即最终答案。",
                "reasoning": "vLLM 推理即最终答案。"
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": 120,
            "completion_tokens": 18,
            "prompt_cache_hit_tokens": 80
        }
    })
    .to_string();
    let http_ok = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        blocking_body.len(),
        blocking_body
    );
    let (base_url, server) = spawn_one_shot_http(http_ok).await;
    let vllm = NativeBackendProvider::new(
        native_backends::vllm(&base_url, "qwen3-32b", "dom.vllm"),
        None,
    )
    .unwrap();
    let req = make_request(vllm.binding(), sample_payload());
    let resp = vllm.complete(&req).await.unwrap();
    let raw_wire_req = server.await.unwrap();
    assert!(raw_wire_req.contains("\"tools\""));
    assert_eq!(resp.content, "");
    assert_eq!(resp.reasoning.as_deref(), Some("vLLM 推理即最终答案。"));
    assert_eq!(resp.visible_answer(), "vLLM 推理即最终答案。");
    assert_eq!(resp.raw_response, blocking_body);
    let usage = resp.usage.as_ref().unwrap();
    // Shenko §13.5: input_tokens stays verbatim 120 (never subtracted by cache_read_tokens!).
    assert_eq!(usage.input_tokens, Some(120));
    assert_eq!(usage.cache_read_tokens, Some(80));

    // 2. NativeBackendProvider streaming SSE reasoning-only reply with choice.usage fallback:
    //    ReasoningDelta stays internal (never leaked to public or journal sinks),
    //    while outcome.response.visible_answer() retains the full reasoning text verbatim.
    let sse_body = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"第一步，\",\"reasoning\":\"第一步，\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"type\":\"reasoning.text\",\"text\":\"第二步。\"}]},\"finish_reason\":\"stop\",\"usage\":{\"prompt_tokens\":64,\"completion_tokens\":9,\"prompt_tokens_details\":{\"cached_tokens\":32,\"cache_write_tokens\":4}}}]}\n\n",
        "data: [DONE]\n\n",
    );
    let http_sse = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        sse_body.len(),
        sse_body
    );
    let (stream_url, stream_server) = spawn_one_shot_http(http_sse).await;
    let vllm_stream = NativeBackendProvider::new(
        native_backends::vllm(&stream_url, "qwen3-32b", "dom.vllm"),
        None,
    )
    .unwrap();
    let sinks = Arc::new(RecordingStreamSinks::default());
    let publisher = BoundedStreamPublisher::new(
        EntityId::new(),
        StreamIdentity::default(),
        Some(Arc::clone(&sinks) as Arc<dyn StreamJournalSink>),
        Some(Arc::clone(&sinks) as Arc<dyn PublicStreamSink>),
    );
    let sreq = make_request(vllm_stream.binding(), sample_payload());
    let outcome = vllm_stream.stream(&sreq, &publisher).await.unwrap();
    let _ = publisher.flush(1000);
    stream_server.await.unwrap();
    assert_eq!(outcome.response.content, "");
    assert_eq!(outcome.response.reasoning.as_deref(), Some("第一步，第二步。"));
    assert_eq!(outcome.response.visible_answer(), "第一步，第二步。");
    assert_eq!(outcome.response.stop_reason, "stop");
    assert_eq!(outcome.response.usage.as_ref().unwrap().input_tokens, Some(64));
    assert_eq!(
        outcome.response.usage.as_ref().unwrap().cache_read_tokens,
        Some(32)
    );
    assert_eq!(
        outcome.response.usage.as_ref().unwrap().cache_write_tokens,
        Some(4)
    );
    // Streaming usage parity with blocking: a profile that leaves
    // `cache_read_tokens_path` unmapped (e.g. `1Cat`) must NOT guess
    // `cache_read_tokens` from SSE `prompt_tokens_details.cached_tokens`.
    let no_cache_profile = native_backends::one_cat("http://127.0.0.1:8000", "m", "dom.one_cat");
    assert!(no_cache_profile.usage.cache_read_tokens_path.is_none());
    let mut no_cache_acc = ProviderAdapter::for_profile(&no_cache_profile).stream_accumulator();
    let no_cache_pub = BoundedStreamPublisher::new(
        EntityId::new(),
        StreamIdentity::default(),
        None,
        None,
    );
    no_cache_acc
        .push_frame(
            &SseFrame {
                event: None,
                data: json!({
                    "choices": [{"delta": {"content": "ok"}, "finish_reason": "stop"}],
                    "usage": {
                        "prompt_tokens": 50,
                        "completion_tokens": 5,
                        "prompt_tokens_details": { "cached_tokens": 25 }
                    }
                })
                .to_string(),
            },
            &no_cache_pub,
            0,
        )
        .unwrap();
    let no_cache_outcome = no_cache_acc.finish(Vec::new());
    let no_cache_usage = no_cache_outcome.response.usage.as_ref().unwrap();
    assert_eq!(no_cache_usage.input_tokens, Some(50));
    assert_eq!(no_cache_usage.output_tokens, Some(5));
    assert_eq!(no_cache_usage.cache_read_tokens, None);
    // Reasoning never leaks into public chunks or durable journal.
    assert!(sinks.public_chunks.lock().unwrap().is_empty());
    assert!(
        !sinks
            .journal_events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, StreamEvent::ReasoningDelta { .. }))
    );

    // 3. Anthropic streaming thinking-only turn preserves reasoning verbatim.
    let anth_sse = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":10,\"output_tokens\":0}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"claude thought\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );
    let http_anth = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        anth_sse.len(),
        anth_sse
    );
    let (anth_url, anth_server) = spawn_one_shot_http(http_anth).await;
    let anthropic = AnthropicProvider::with_endpoint("k".into(), anth_url, "claude-opus-5-5");
    let anth_sinks = Arc::new(RecordingStreamSinks::default());
    let anth_pub = BoundedStreamPublisher::new(
        EntityId::new(),
        StreamIdentity::default(),
        Some(Arc::clone(&anth_sinks) as Arc<dyn StreamJournalSink>),
        Some(Arc::clone(&anth_sinks) as Arc<dyn PublicStreamSink>),
    );
    let areq = make_request(anthropic.binding(), sample_payload());
    let anth_outcome = anthropic.stream(&areq, &anth_pub).await.unwrap();
    anth_server.await.unwrap();
    assert_eq!(anth_outcome.response.content, "");
    assert_eq!(
        anth_outcome.response.reasoning.as_deref(),
        Some("claude thought")
    );
    assert_eq!(anth_outcome.response.visible_answer(), "claude thought");
    assert_eq!(anth_outcome.response.stop_reason, "end_turn");
    assert!(anth_sinks.public_chunks.lock().unwrap().is_empty());
}

#[tokio::test]
async fn supports_finish_reason_false_vs_true_honors_unknown_termination() {
    // Stream closes cleanly without any `finish_reason`.
    let no_finish_sse = "data: {\"choices\":[{\"delta\":{\"content\":\"partial ok\"}}]}\n\ndata: [DONE]\n\n";
    let http_resp = format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        no_finish_sse.len(),
        no_finish_sse
    );

    // Default (`supports_finish_reason = true`): missing finish_reason MUST stay Unknown!
    let (url1, srv1) = spawn_one_shot_http(http_resp.clone()).await;
    let (broker1, handle1) =
        Broker::with_local_provider(LocalModelProvider::new(url1, "m".into()), 1).unwrap();
    let run1 = tokio::spawn(broker1.run());
    let (tx1, rx1) = tokio::sync::oneshot::channel();
    let sinks1 = Arc::new(RecordingStreamSinks::default());
    handle1
        .submit_stream(
            BrokeredCall {
                purpose: RequestPurpose::Subject,
                request: InferenceRequest {
                    request_id: EntityId::new(),
                    agent_id: EntityId::new(),
                    conversation_id: EntityId::new(),
                    provider_binding: handle1.binding().clone(),
                    priority: InferencePriority::Subject,
                    epoch: ControllerEpoch(1),
                    payload: sample_payload(),
                    result_tx: tx1,
                },
            },
            StreamIdentity::default(),
            Some(sinks1 as Arc<dyn StreamJournalSink>),
            None,
        )
        .unwrap();
    let res1 = rx1.await.unwrap();
    srv1.await.unwrap();
    assert_eq!(res1.status, InferenceStatus::Failed);
    assert_eq!(res1.termination.kind, TerminationKind::Unknown);
    run1.abort();

    // Explicit declared `supports_finish_reason: Some(false)`: infers `stop` at clean EOF.
    let (url2, srv2) = spawn_one_shot_http(http_resp).await;
    let local_no_fr = LocalModelProvider::new(url2, "m".into()).with_compat(
        OpenAiCompletionsCompat {
            supports_finish_reason: Some(false),
            ..OpenAiCompletionsCompat::default()
        },
    );
    let domain2 = ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: "dom.no_fr".into(),
            engine_identity: "no_fr".into(),
            engine_incarnation: None,
            epoch: 1,
        },
        1,
        CapacityProvenance::Configured,
        None,
        CapacityProvenance::Unknown,
    );
    let (broker2, handle2) = Broker::with_runtime(Arc::new(local_no_fr), domain2).unwrap();
    let run2 = tokio::spawn(broker2.run());
    let (tx2, rx2) = tokio::sync::oneshot::channel();
    let sinks2 = Arc::new(RecordingStreamSinks::default());
    handle2
        .submit_stream(
            BrokeredCall {
                purpose: RequestPurpose::Subject,
                request: InferenceRequest {
                    request_id: EntityId::new(),
                    agent_id: EntityId::new(),
                    conversation_id: EntityId::new(),
                    provider_binding: handle2.binding().clone(),
                    priority: InferencePriority::Subject,
                    epoch: ControllerEpoch(1),
                    payload: sample_payload(),
                    result_tx: tx2,
                },
            },
            StreamIdentity::default(),
            Some(sinks2 as Arc<dyn StreamJournalSink>),
            None,
        )
        .unwrap();
    let res2 = rx2.await.unwrap();
    srv2.await.unwrap();
    assert_eq!(res2.status, InferenceStatus::Success);
    assert_eq!(res2.termination.kind, TerminationKind::ProviderTerminal);
    assert_eq!(res2.response.as_ref().unwrap().stop_reason, "stop");
    assert_eq!(res2.response.as_ref().unwrap().content, "partial ok");
    run2.abort();

    // Inline OpenAI SSE error frame surfaces verbatim instead of silently succeeding.
    let err = parse_stream_frame(
        ApiProtocol::OpenAiCompletions,
        &SseFrame {
            event: None,
            data: json!({ "error": { "message": "upstream overloaded" } }).to_string(),
        },
    )
    .unwrap_err();
    assert_eq!(
        err,
        StreamParseError::ProviderError("upstream overloaded".into())
    );
}

#[tokio::test]
async fn raw_http_rejection_and_error_passthrough_without_journal_leak() {
    // 1. HTTP 400 rejection preserves verbatim error body + allowlisted rate-limit headers.
    let raw_err = r#"{"error":{"type":"invalid_request_error","message":"secret-sentinel-body"}}"#;
    let http_400 = format!(
        "HTTP/1.1 400 Bad Request\r\ncontent-type: application/json\r\nanthropic-ratelimit-requests-remaining: 0\r\nx-unrelated-secret: leak\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        raw_err.len(),
        raw_err
    );
    let (url_400, srv_400) = spawn_one_shot_http(http_400).await;
    let provider_400 = LocalModelProvider::new(url_400, "m".into());
    let req_400 = make_request(provider_400.binding(), sample_payload());
    let err_400 = provider_400.complete(&req_400).await.unwrap_err();
    srv_400.await.unwrap();
    let rejection = err_400
        .downcast_ref::<ProviderRejection>()
        .expect("400 must produce typed ProviderRejection");
    assert_eq!(rejection.http_status, 400);
    assert_eq!(rejection.raw_body.as_deref(), Some(raw_err));
    assert_eq!(
        rejection.ratelimit_headers,
        vec![("anthropic-ratelimit-requests-remaining".into(), "0".into())]
    );

    // 2. HTTP 503 preserves verbatim body on ProviderHttpError, stays TerminationKind::Unknown
    //    through the broker, and NEVER leaks raw_body into RuntimeErrorSink.
    let raw_503 = r#"{"error":"upstream 503 secret-sentinel-503"}"#;
    let http_503 = format!(
        "HTTP/1.1 503 Service Unavailable\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        raw_503.len(),
        raw_503
    );
    let (url_503_direct, srv_503_direct) = spawn_one_shot_http(http_503.clone()).await;
    let provider_503 = LocalModelProvider::new(url_503_direct, "m".into());
    let req_503 = make_request(provider_503.binding(), sample_payload());
    let err_503 = provider_503.complete(&req_503).await.unwrap_err();
    srv_503_direct.await.unwrap();
    let http_err = err_503
        .downcast_ref::<ProviderHttpError>()
        .expect("503 must produce typed ProviderHttpError");
    assert_eq!(http_err.http_status, 503);
    assert_eq!(http_err.raw_body.as_deref(), Some(raw_503));

    let (url_503_broker, srv_503_broker) = spawn_one_shot_http(http_503).await;
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(url_503_broker, "m".into()), 1)
            .unwrap();
    let error_sink = Arc::new(RecordingErrorSink::default());
    handle.set_runtime_error_sink(Arc::clone(&error_sink) as Arc<dyn RuntimeErrorSink>);
    let run = tokio::spawn(broker.run());
    let (tx, rx) = tokio::sync::oneshot::channel();
    handle
        .submit(InferenceRequest {
            request_id: EntityId::new(),
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(),
            priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1),
            payload: sample_payload(),
            result_tx: tx,
        })
        .unwrap();
    let result = rx.await.unwrap();
    srv_503_broker.await.unwrap();
    assert_eq!(result.status, InferenceStatus::Failed);
    assert_eq!(result.termination.kind, TerminationKind::Unknown);
    let reports = error_sink.reports.lock().unwrap();
    assert!(!reports.is_empty());
    assert!(
        reports
            .iter()
            .all(|r| !r.message.contains("secret-sentinel-503")),
        "runtime error journal must never copy provider response text"
    );
    run.abort();
}
