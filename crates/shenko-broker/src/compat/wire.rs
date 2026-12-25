//! Unified request projection across provider wire protocols.
//!
//! Translates Shenko's sealed [`InferencePayload`] or a derived
//! [`NormalizedTranscript`] into exact wire JSON for:
//!
//! * [`ApiProtocol::OpenAiCompletions`] (OpenAI, vLLM, SGLang, llama.cpp,
//!   NInfer, Strata, 1Cat-vLLM, Qwen/DashScope, DeepSeek, OpenRouter, Together,
//!   z.ai, Baseten, Ant-Ling)
//! * [`ApiProtocol::OpenAiResponses`] (OpenAI Responses, NInfer Responses)
//! * [`ApiProtocol::AnthropicMessages`] (Anthropic Claude API with versioned
//!   2026-10-21 rules)
//! * [`ApiProtocol::GoogleGenerativeAi`] (Gemini `generateContent` / SSE)
//!
//! All `payload.native_options` that do not collide with reserved sealed
//! envelope fields (or version-forbidden Anthropic sampling keys) pass through
//! verbatim (§13.7 passthrough invariant).

use std::borrow::Cow;
use std::collections::BTreeMap;

use anyhow::Result;
use base64::Engine as _;

use crate::anthropic_rules::{
    ANTHROPIC_API_VERSION, FORBIDDEN_SAMPLING_KEYS, RESERVED_ENVELOPE_FIELDS,
    AnthropicRuleSet, validate_messages as validate_anthropic_messages,
    validate_native_options as validate_anthropic_native_options,
};
use crate::compat::messages::{
    NormalizedMessage, NormalizedPart, NormalizedTranscript, TranscriptTransformOptions,
    split_error_tool_result_images, transform_transcript,
};
use crate::compat::schema::{
    ApiProtocol, ChatTemplateKwargValue, ChatTemplateVar, CompatProvenance, MIN_ANSWER_TOKENS,
    ResolvedAnthropicMessagesCompat, ResolvedGoogleGenerativeAiCompat,
    ResolvedOpenAiCompletionsCompat, ResolvedOpenAiResponsesCompat, ResolvedProviderCompat,
    SessionAffinityFormat, ThinkingBudgets, ThinkingFormat, ThinkingLevel, resolve_provider_compat,
};
use crate::profile::ProviderProfile;
use crate::request::InferencePart;
use crate::request::{
    InferencePayload, ProviderWireError, base64_image_bytes, validate_image_part,
};

/// Optional reasoning / session parameters applied during request projection
/// (mirrors `pi-ai/src/api/simple-options.ts`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningRequestOptions {
    /// Logical reasoning effort level (`None` leaves reasoning controls unset
    /// unless the caller sealed them directly in `native_options`).
    pub reasoning_level: Option<ThinkingLevel>,
    /// Per-level token budgets used when a `thinking_token_budget_field` or
    /// budgeted thinking protocol is active.
    pub thinking_budgets: ThinkingBudgets,
    /// Optional explicit reasoning token budget overriding the level table.
    pub explicit_thinking_budget: Option<u64>,
    /// Optional session identifier for providers with session-affinity headers.
    pub session_id: Option<String>,
}

impl ReasoningRequestOptions {
    pub fn is_reasoning_enabled(&self) -> bool {
        self.reasoning_level.is_some_and(ThinkingLevel::is_enabled)
            || self.explicit_thinking_budget.is_some_and(|b| b > 0)
    }
}

/// The rendered wire request produced by the unified adapter.
#[derive(Debug, Clone, PartialEq)]
pub struct ProjectedRequest {
    pub protocol: ApiProtocol,
    pub endpoint_path: String,
    pub body: serde_json::Value,
    pub extra_headers: Vec<(String, String)>,
}

/// Cap a thinking budget so at least [`MIN_ANSWER_TOKENS`] remain under a
/// shared `max_tokens` response ceiling (mirrors `pi-ai`
/// `clampThinkingBudgetToAnswerRoom`).
pub fn clamp_thinking_budget_to_answer_room(thinking_budget: u64, ceiling: u64) -> u64 {
    thinking_budget.min(ceiling.saturating_sub(MIN_ANSWER_TOKENS))
}

/// Compute `(max_tokens, thinking_budget)` when thinking shares the response
/// ceiling (mirrors `pi-ai` `adjustMaxTokensForThinking`).
pub fn adjust_max_tokens_for_thinking(
    base_max_tokens: Option<u64>,
    model_max_tokens: u64,
    reasoning_level: ThinkingLevel,
    custom_budgets: ThinkingBudgets,
) -> (u64, u64) {
    let mut thinking_budget = custom_budgets.budget_for(reasoning_level).unwrap_or(0);
    let max_tokens = match base_max_tokens {
        None => model_max_tokens,
        Some(base) => base.saturating_add(thinking_budget).min(model_max_tokens),
    };
    if max_tokens <= thinking_budget {
        thinking_budget = clamp_thinking_budget_to_answer_room(thinking_budget, max_tokens);
    }
    (max_tokens, thinking_budget)
}

/// Project a sealed [`InferencePayload`] for one [`ProviderProfile`] using its
/// resolved compat settings.
pub fn project_request(
    profile: &ProviderProfile,
    payload: &InferencePayload,
    model: &str,
    stream: bool,
) -> Result<ProjectedRequest> {
    let compat = resolve_provider_compat(profile);
    project_request_with_options(
        profile,
        &compat,
        payload,
        model,
        stream,
        &ReasoningRequestOptions::default(),
    )
}

/// Project a sealed [`InferencePayload`] with explicit resolved compat and
/// reasoning options.
pub fn project_request_with_options(
    profile: &ProviderProfile,
    compat: &ResolvedProviderCompat,
    payload: &InferencePayload,
    model: &str,
    stream: bool,
    options: &ReasoningRequestOptions,
) -> Result<ProjectedRequest> {
    // Enforce Anthropic 2026-10-21 message/option rules on the raw sealed
    // payload BEFORE any transcript normalization so violations are reported
    // explicitly rather than silently rewritten (§47.4).
    if compat.protocol() == ApiProtocol::AnthropicMessages {
        let api_version = profile
            .api_version
            .as_deref()
            .unwrap_or(ANTHROPIC_API_VERSION);
        validate_anthropic_messages(&payload.messages, api_version)
            .map_err(|violation| ProviderWireError::MessageRule(violation.to_string()))?;
        validate_anthropic_native_options(&payload.native_options, api_version)
            .map_err(|violation| match violation {
                crate::anthropic_rules::AnthropicRuleViolation::ForbiddenSampling(key) => {
                    ProviderWireError::ForbiddenSampling(key)
                }
                crate::anthropic_rules::AnthropicRuleViolation::ReservedOption(key) => {
                    ProviderWireError::ReservedOption(key)
                }
                other => ProviderWireError::MessageRule(other.to_string()),
            })?;
    }

    // Of these protocols only OpenAI completions engines take frames as video.
    if compat.protocol() != ApiProtocol::OpenAiCompletions
        && payload.messages.iter().flat_map(|message| &message.parts).any(|part| matches!(part, InferencePart::Video { .. }))
    {
        return Err(ProviderWireError::InvalidImagePart("this protocol has no video part".into()).into());
    }
    let transcript = NormalizedTranscript::from_inference_payload(payload);
    let transform_opts = TranscriptTransformOptions {
        target_origin: None,
        vision_supported: None,
        reasoning_enabled: options.is_reasoning_enabled(),
        synthesize_orphaned_tool_results: false,
    };
    project_transcript(profile, compat, &transcript, model, stream, options, &transform_opts)
}

/// Project a [`NormalizedTranscript`] through cross-provider normalization and
/// into wire JSON for the resolved [`ApiProtocol`].
pub fn project_transcript(
    profile: &ProviderProfile,
    compat: &ResolvedProviderCompat,
    transcript: &NormalizedTranscript,
    model: &str,
    stream: bool,
    options: &ReasoningRequestOptions,
    transform_opts: &TranscriptTransformOptions,
) -> Result<ProjectedRequest> {
    let normalized = transform_transcript(transcript, compat, transform_opts);
    let max_tokens = normalized.max_tokens;
    let endpoint_path = compat.protocol().endpoint_path(model, stream);

    match compat {
        ResolvedProviderCompat::OpenAiCompletions(c) => {
            let (body, extra_headers) = project_openai_completions(
                c,
                &normalized,
                model,
                max_tokens,
                stream,
                options,
            )?;
            Ok(ProjectedRequest {
                protocol: ApiProtocol::OpenAiCompletions,
                endpoint_path,
                body,
                extra_headers,
            })
        }
        ResolvedProviderCompat::OpenAiResponses(c) => {
            let (body, extra_headers) =
                project_openai_responses(c, &normalized, model, max_tokens, stream, options)?;
            Ok(ProjectedRequest {
                protocol: ApiProtocol::OpenAiResponses,
                endpoint_path,
                body,
                extra_headers,
            })
        }
        ResolvedProviderCompat::AnthropicMessages(c) => {
            let api_version = profile
                .api_version
                .as_deref()
                .unwrap_or(ANTHROPIC_API_VERSION);
            let (body, extra_headers) = project_anthropic_messages(
                c,
                api_version,
                &normalized,
                model,
                max_tokens.unwrap_or(profile.default_max_tokens),
                stream,
                options,
            )?;
            Ok(ProjectedRequest {
                protocol: ApiProtocol::AnthropicMessages,
                endpoint_path,
                body,
                extra_headers,
            })
        }
        ResolvedProviderCompat::GoogleGenerativeAi(c) => {
            let body =
                project_google_generative_ai(c, &normalized, max_tokens, options)?;
            Ok(ProjectedRequest {
                protocol: ApiProtocol::GoogleGenerativeAi,
                endpoint_path,
                body,
                extra_headers: Vec::new(),
            })
        }
    }
}

fn project_openai_completions(
    compat: &ResolvedOpenAiCompletionsCompat,
    transcript: &NormalizedTranscript,
    model: &str,
    max_tokens: Option<u64>,
    stream: bool,
    options: &ReasoningRequestOptions,
) -> Result<(serde_json::Value, Vec<(String, String)>)> {
    let reasoning_active = options.is_reasoning_enabled();
    let use_developer_role = match compat.supports_developer_role.provenance {
        CompatProvenance::Declared | CompatProvenance::Probed => {
            compat.supports_developer_role.value
        }
        CompatProvenance::HeuristicDefault => {
            compat.supports_developer_role.value && reasoning_active
        }
    };
    let instruction_role = if use_developer_role {
        "developer"
    } else {
        "system"
    };

    let mut messages: Vec<serde_json::Value> = Vec::with_capacity(transcript.messages.len() + 1);
    if !transcript.system_prompt.is_empty() {
        messages.push(serde_json::json!({
            "role": instruction_role,
            "content": transcript.system_prompt,
        }));
    }

    for msg in &transcript.messages {
        render_openai_completions_message(msg, compat, instruction_role, reasoning_active, &mut messages)?;
    }

    let mut body = serde_json::json!({
        "model": model,
        "messages": messages,
    });
    if let Some(max_tokens) = max_tokens {
        body[compat.max_tokens_field.value.as_str()] = serde_json::Value::from(max_tokens);
    }

    if compat.supports_store.value {
        body["store"] = serde_json::Value::Bool(false);
    }

    if !transcript.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(transcript.tools.clone());
        if compat.zai_tool_stream.value {
            body["tool_stream"] = serde_json::Value::Bool(true);
        }
    } else if transcript.has_tool_history() {
        body["tools"] = serde_json::Value::Array(Vec::new());
    }

    if let Some(priority) = compat.vllm_priority.value {
        body["priority"] = serde_json::Value::from(priority);
    }

    // Reasoning / thinking format projection (mirrors pi-ai/src/api/openai-completions.ts).
    apply_openai_completions_thinking(&mut body, compat, max_tokens, options);

    if stream {
        body["stream"] = serde_json::Value::Bool(true);
        if compat.supports_usage_in_streaming.value {
            body["stream_options"] = serde_json::json!({ "include_usage": true });
        }
    }

    // Verbatim native_options passthrough (rejecting reserved envelope fields
    // and conflicting compat-projected fields before sealing; Decision 0011 §1).
    merge_native_options(&mut body, &transcript.native_options, false)?;

    let mut extra_headers = Vec::new();
    if compat.send_session_affinity_headers.value
        && let Some(session_id) = options.session_id.as_deref().filter(|s| !s.is_empty())
    {
        match compat.session_affinity_format.value {
            SessionAffinityFormat::OpenRouter => {
                extra_headers.push(("x-session-id".to_string(), session_id.to_string()));
            }
            SessionAffinityFormat::OpenAi => {
                extra_headers.push(("session_id".to_string(), session_id.to_string()));
                extra_headers.push(("x-client-request-id".to_string(), session_id.to_string()));
                extra_headers.push(("x-session-affinity".to_string(), session_id.to_string()));
            }
            SessionAffinityFormat::OpenAiNosession => {
                extra_headers.push(("x-client-request-id".to_string(), session_id.to_string()));
                extra_headers.push(("x-session-affinity".to_string(), session_id.to_string()));
            }
        }
    }

    Ok((body, extra_headers))
}

fn render_openai_completions_message(
    msg: &NormalizedMessage,
    compat: &ResolvedOpenAiCompletionsCompat,
    instruction_role: &str,
    reasoning_active: bool,
    out: &mut Vec<serde_json::Value>,
) -> Result<()> {
    // Handle structured tool results first.
    if msg
        .parts
        .iter()
        .any(|p| matches!(p, NormalizedPart::ToolResult { .. }))
    {
        let mut attached_images: Vec<serde_json::Value> = Vec::new();
        for part in &msg.parts {
            if let NormalizedPart::ToolResult {
                tool_call_id,
                tool_name,
                content,
                ..
            } = part
            {
                let mut text_segments = Vec::new();
                for sub in content {
                    if let NormalizedPart::Image { media_type, bytes } = sub {
                        attached_images.push(openai_image_url_block(media_type, bytes)?);
                    } else if let Some(text) = normalized_part_text(sub) {
                        text_segments.push(text.into_owned());
                    }
                }
                let joined = text_segments.join("\n");
                let text = if !joined.trim().is_empty() {
                    joined
                } else if !attached_images.is_empty() {
                    "(see attached image)".to_string()
                } else {
                    "(no tool output)".to_string()
                };
                let mut obj = serde_json::json!({
                    "role": "tool",
                    "tool_call_id": tool_call_id,
                    "content": text,
                });
                if compat.requires_tool_result_name.value
                    && let Some(name) = tool_name.as_deref().filter(|n| !n.is_empty())
                {
                    obj["name"] = serde_json::Value::String(name.to_string());
                }
                out.push(obj);
            }
        }
        if !attached_images.is_empty() {
            if compat.requires_assistant_after_tool_result.value {
                let mut bridge = serde_json::json!({
                    "role": "assistant",
                    "content": "I have processed the tool results.",
                });
                if compat.requires_reasoning_content_on_assistant_messages.value && reasoning_active {
                    bridge["reasoning_content"] = serde_json::Value::String(String::new());
                }
                out.push(bridge);
            }
            let mut blocks = Vec::with_capacity(attached_images.len() + 1);
            blocks.push(serde_json::json!({
                "type": "text",
                "text": "Attached image(s) from tool result:",
            }));
            blocks.extend(attached_images);
            out.push(serde_json::json!({
                "role": "user",
                "content": blocks,
            }));
        }
        return Ok(());
    }

    if msg.role == "assistant" {
        let mut tool_calls = Vec::new();
        let mut thinking_texts = Vec::new();
        let mut reasoning_signature: Option<&str> = None;
        let mut reasoning_details: Option<&Vec<serde_json::Value>> = None;
        let mut content_parts = Vec::new();

        for part in &msg.parts {
            match part {
                NormalizedPart::ToolCall {
                    id,
                    name,
                    arguments,
                } => {
                    let args_str = match arguments {
                        serde_json::Value::String(s) => s.clone(),
                        other => serde_json::to_string(other)?,
                    };
                    tool_calls.push(serde_json::json!({
                        "id": id,
                        "type": "function",
                        "function": {
                            "name": name,
                            "arguments": args_str,
                        }
                    }));
                }
                NormalizedPart::Thinking {
                    text,
                    signature,
                    reasoning_details: details,
                } => {
                    if !text.is_empty() {
                        thinking_texts.push(text.as_str());
                    }
                    if reasoning_signature.is_none() {
                        reasoning_signature = signature.as_deref();
                    }
                    if reasoning_details.is_none() {
                        reasoning_details = details.as_ref();
                    }
                }
                other => content_parts.push(other),
            }
        }

        let content_val = render_openai_parts(&content_parts)?;
        let mut obj = serde_json::json!({
            "role": "assistant",
            "content": content_val,
        });

        if !tool_calls.is_empty() {
            obj["tool_calls"] = serde_json::Value::Array(tool_calls);
        }

        if let Some(details) = reasoning_details {
            obj["reasoning_details"] = serde_json::Value::Array(details.clone());
        } else if let Some(explicit_reasoning) = &msg.reasoning_content {
            let field = reasoning_signature
                .filter(|s| matches!(*s, "reasoning_content" | "reasoning" | "reasoning_text"))
                .unwrap_or("reasoning_content");
            obj[field] = serde_json::Value::String(explicit_reasoning.clone());
        } else if !thinking_texts.is_empty() {
            let field = reasoning_signature
                .filter(|s| matches!(*s, "reasoning_content" | "reasoning" | "reasoning_text"))
                .unwrap_or("reasoning_content");
            obj[field] = serde_json::Value::String(thinking_texts.join("\n"));
        } else if compat.requires_reasoning_content_on_assistant_messages.value && reasoning_active {
            obj["reasoning_content"] = serde_json::Value::String(String::new());
        }

        out.push(obj);
        return Ok(());
    }

    let role = if msg.is_system_like() {
        instruction_role
    } else {
        msg.role.as_str()
    };
    let part_refs: Vec<&NormalizedPart> = msg.parts.iter().collect();
    out.push(serde_json::json!({
        "role": role,
        "content": render_openai_parts(&part_refs)?,
    }));
    Ok(())
}

fn apply_openai_completions_thinking(
    body: &mut serde_json::Value,
    compat: &ResolvedOpenAiCompletionsCompat,
    max_tokens: Option<u64>,
    options: &ReasoningRequestOptions,
) {
    let Some(level) = options.reasoning_level else {
        // Even if reasoning_level is None, honor explicit thinking budget when
        // both explicit_thinking_budget and a budget field are set.
        if let Some(budget_field) = compat.thinking_token_budget_field.value
            && let Some(explicit_budget) = options.explicit_thinking_budget
        {
            let clamped = match max_tokens {
                Some(cap) => clamp_thinking_budget_to_answer_room(explicit_budget, cap),
                None => explicit_budget,
            };
            if clamped > 0 {
                body[budget_field.as_str()] = serde_json::Value::from(clamped);
            }
        }
        return;
    };

    let enabled = level.is_enabled();
    let mapped_effort = resolve_mapped_effort(compat, level);
    let raw_budget = options
        .explicit_thinking_budget
        .or_else(|| options.thinking_budgets.budget_for(level));
    let clamped_budget = if enabled {
        raw_budget
            .map(|b| match max_tokens {
                Some(cap) => clamp_thinking_budget_to_answer_room(b, cap),
                None => b,
            })
            .filter(|b| *b > 0)
    } else {
        None
    };

    match compat.thinking_format.value {
        ThinkingFormat::Zai => {
            body["thinking"] = if enabled {
                serde_json::json!({ "type": "enabled", "clear_thinking": false })
            } else {
                serde_json::json!({ "type": "disabled" })
            };
            if enabled
                && compat.supports_reasoning_effort.value
                && let Some(effort) = mapped_effort
            {
                body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
            }
        }
        ThinkingFormat::Qwen => {
            body["enable_thinking"] = serde_json::Value::Bool(enabled);
            if enabled
                && compat.supports_reasoning_effort.value
                && let Some(effort) = mapped_effort
            {
                body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
            }
        }
        ThinkingFormat::QwenChatTemplate => {
            body["chat_template_kwargs"] = serde_json::json!({
                "enable_thinking": enabled,
                "preserve_thinking": true,
            });
        }
        ThinkingFormat::ChatTemplate => {
            if let Some(kwargs) = resolve_chat_template_values(
                &compat.chat_template_kwargs.value,
                compat,
                level,
                clamped_budget,
            ) {
                body["chat_template_kwargs"] = serde_json::Value::Object(kwargs);
            }
        }
        ThinkingFormat::Baseten => {
            if let Some(args) = resolve_chat_template_values(
                &compat.chat_template_args.value,
                compat,
                level,
                clamped_budget,
            ) {
                body["chat_template_args"] = serde_json::Value::Object(args);
            }
            if compat.supports_reasoning_effort.value
                && let Some(effort) = mapped_effort
            {
                body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
            }
        }
        ThinkingFormat::DeepSeek => {
            if enabled {
                body["thinking"] = serde_json::json!({ "type": "enabled" });
            } else if compat.map_thinking_level(ThinkingLevel::Off) != Some(None) {
                body["thinking"] = serde_json::json!({ "type": "disabled" });
            }
            if enabled
                && compat.supports_reasoning_effort.value
                && let Some(effort) = mapped_effort
            {
                body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
            }
        }
        ThinkingFormat::OpenRouter => {
            if enabled {
                if let Some(effort) = mapped_effort {
                    body["reasoning"] = serde_json::json!({ "effort": effort });
                }
            } else if compat.map_thinking_level(ThinkingLevel::Off) != Some(None) {
                let off_val = compat
                    .map_thinking_level(ThinkingLevel::Off)
                    .flatten()
                    .unwrap_or("none");
                body["reasoning"] = serde_json::json!({ "effort": off_val });
            }
        }
        ThinkingFormat::AntLing => {
            if enabled
                && let Some(Some(effort)) = compat.map_thinking_level(level)
            {
                body["reasoning"] = serde_json::json!({ "effort": effort });
            }
        }
        ThinkingFormat::Together => {
            body["reasoning"] = serde_json::json!({ "enabled": enabled });
            if enabled
                && compat.supports_reasoning_effort.value
                && let Some(effort) = mapped_effort
            {
                body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
            }
        }
        ThinkingFormat::StringThinking => {
            if enabled {
                if let Some(effort) = mapped_effort {
                    body["thinking"] = serde_json::Value::String(effort.to_string());
                }
            } else if compat.map_thinking_level(ThinkingLevel::Off) != Some(None) {
                let off_val = compat
                    .map_thinking_level(ThinkingLevel::Off)
                    .flatten()
                    .unwrap_or("none");
                body["thinking"] = serde_json::Value::String(off_val.to_string());
            }
        }
        ThinkingFormat::OpenAi => {
            if compat.supports_reasoning_effort.value {
                if enabled {
                    if let Some(effort) = mapped_effort {
                        body["reasoning_effort"] = serde_json::Value::String(effort.to_string());
                    }
                } else if let Some(Some(off_val)) = compat.map_thinking_level(ThinkingLevel::Off) {
                    body["reasoning_effort"] = serde_json::Value::String(off_val.to_string());
                }
            }
        }
    }

    // Cap reasoning with the top-level budget field independent of
    // thinking_format (mirrors pi-ai/src/api/openai-completions.ts:545-551).
    if let Some(budget_field) = compat.thinking_token_budget_field.value
        && let Some(budget) = clamped_budget
    {
        body[budget_field.as_str()] = serde_json::Value::from(budget);
    }
}

fn resolve_mapped_effort(
    compat: &ResolvedOpenAiCompletionsCompat,
    level: ThinkingLevel,
) -> Option<&str> {
    match compat.map_thinking_level(level) {
        Some(Some(mapped)) => Some(mapped),
        Some(None) => None,
        None => level.is_enabled().then_some(level.as_str()),
    }
}

fn resolve_chat_template_values(
    template: &BTreeMap<String, ChatTemplateKwargValue>,
    compat: &ResolvedOpenAiCompletionsCompat,
    level: ThinkingLevel,
    clamped_budget: Option<u64>,
) -> Option<serde_json::Map<String, serde_json::Value>> {
    let mut resolved = serde_json::Map::new();
    let enabled = level.is_enabled();
    for (key, value) in template {
        let maybe_val = match value {
            ChatTemplateKwargValue::String(s) => Some(serde_json::Value::String(s.clone())),
            ChatTemplateKwargValue::Int(n) => Some(serde_json::Value::from(*n)),
            ChatTemplateKwargValue::Bool(b) => Some(serde_json::Value::Bool(*b)),
            ChatTemplateKwargValue::Null => Some(serde_json::Value::Null),
            ChatTemplateKwargValue::Var { var, omit_when_off } => {
                if !enabled && *omit_when_off {
                    None
                } else {
                    match var {
                        ChatTemplateVar::ThinkingEnabled => Some(serde_json::Value::Bool(enabled)),
                        ChatTemplateVar::ThinkingBudget => {
                            clamped_budget.map(serde_json::Value::from)
                        }
                        ChatTemplateVar::ThinkingEffort => resolve_mapped_effort(compat, level)
                            .map(|effort| serde_json::Value::String(effort.to_string())),
                    }
                }
            }
        };
        if let Some(v) = maybe_val {
            resolved.insert(key.clone(), v);
        }
    }
    (!resolved.is_empty()).then_some(resolved)
}

fn project_openai_responses(
    compat: &ResolvedOpenAiResponsesCompat,
    transcript: &NormalizedTranscript,
    model: &str,
    max_tokens: Option<u64>,
    stream: bool,
    options: &ReasoningRequestOptions,
) -> Result<(serde_json::Value, Vec<(String, String)>)> {
    // Pre-scan linearly so only call_ids with an earlier assistant ToolCall and
    // a later ToolResult emit paired function_call / function_call_output items.
    // Unpaired or duplicate tool items (e.g. post-rollback/compaction/fork)
    // degrade cleanly to readable text blocks without dropping ledger history.
    let mut seen_call_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut paired_calls: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for msg in &transcript.messages {
        if msg.role == "assistant" {
            for part in &msg.parts {
                if let NormalizedPart::ToolCall { id, .. } = part
                    && !id.is_empty()
                {
                    seen_call_ids.insert(id.as_str());
                }
            }
        } else {
            for part in &msg.parts {
                if let NormalizedPart::ToolResult { tool_call_id, .. } = part
                    && !tool_call_id.is_empty()
                    && seen_call_ids.contains(tool_call_id.as_str())
                {
                    paired_calls.insert(tool_call_id.as_str());
                }
            }
        }
    }

    let mut emitted_calls: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut emitted_results: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut input: Vec<serde_json::Value> = Vec::with_capacity(transcript.messages.len());
    for msg in &transcript.messages {
        if msg.role == "assistant" {
            let mut text_blocks = Vec::new();
            let mut call_items = Vec::new();
            for part in &msg.parts {
                match part {
                    NormalizedPart::ToolCall {
                        id,
                        name,
                        arguments,
                    } => {
                        let args = match arguments {
                            serde_json::Value::String(s) => s.clone(),
                            other => serde_json::to_string(other)?,
                        };
                        if !id.is_empty()
                            && paired_calls.contains(id.as_str())
                            && emitted_calls.insert(id.as_str())
                        {
                            call_items.push(serde_json::json!({
                                "type": "function_call",
                                "call_id": id,
                                "name": name,
                                "arguments": args,
                            }));
                        } else {
                            text_blocks.push(serde_json::json!({
                                "type": "output_text",
                                "text": format!("[unpaired tool call {name} (call_id={id})]: {args}"),
                            }));
                        }
                    }
                    NormalizedPart::ToolResult {
                        tool_call_id,
                        content: result_content,
                        ..
                    } => {
                        let output_val = render_responses_tool_output(result_content)?;
                        let text_repr = match &output_val {
                            serde_json::Value::String(s) => s.clone(),
                            other => serde_json::to_string(other)?,
                        };
                        text_blocks.push(serde_json::json!({
                            "type": "output_text",
                            "text": format!("[orphaned tool result (call_id={tool_call_id})]: {text_repr}"),
                        }));
                    }
                    other => {
                        if let Some(text) = normalized_part_text(other)
                            && !text.is_empty()
                        {
                            text_blocks.push(serde_json::json!({
                                "type": "output_text",
                                "text": text,
                            }));
                        }
                    }
                }
            }
            if !text_blocks.is_empty() {
                input.push(serde_json::json!({
                    "type": "message",
                    "role": "assistant",
                    "content": text_blocks,
                }));
            }
            input.extend(call_items);
            continue;
        }

        let mut tool_output_items = Vec::new();
        let mut content = Vec::with_capacity(msg.parts.len());
        for part in &msg.parts {
            match part {
                NormalizedPart::ToolResult {
                    tool_call_id,
                    content: result_content,
                    ..
                } => {
                    let output_val = render_responses_tool_output(result_content)?;
                    if !tool_call_id.is_empty()
                        && emitted_calls.contains(tool_call_id.as_str())
                        && paired_calls.contains(tool_call_id.as_str())
                        && emitted_results.insert(tool_call_id.as_str())
                    {
                        tool_output_items.push(serde_json::json!({
                            "type": "function_call_output",
                            "call_id": tool_call_id,
                            "output": output_val,
                        }));
                    } else {
                        let text_repr = match &output_val {
                            serde_json::Value::String(s) => s.clone(),
                            other => serde_json::to_string(other)?,
                        };
                        content.push(serde_json::json!({
                            "type": "input_text",
                            "text": format!("[orphaned tool result (call_id={tool_call_id})]: {text_repr}"),
                        }));
                    }
                }
                NormalizedPart::Image { media_type, bytes } => {
                    validate_image_part(media_type, bytes)?;
                    content.push(serde_json::json!({
                        "type": "input_image",
                        "detail": "auto",
                        "image_url": format!("data:{media_type};base64,{}", base64_image_bytes(bytes)),
                    }));
                }
                other => {
                    if let Some(text) = normalized_part_text(other) {
                        content.push(serde_json::json!({
                            "type": "input_text",
                            "text": text,
                        }));
                    }
                }
            }
        }
        input.extend(tool_output_items);
        if !content.is_empty() || msg.parts.is_empty() {
            let role = if msg.is_system_like() {
                if compat.supports_developer_role.value {
                    "developer"
                } else {
                    "system"
                }
            } else if msg.role == "tool" {
                "user"
            } else {
                msg.role.as_str()
            };
            input.push(serde_json::json!({
                "type": "message",
                "role": role,
                "content": content,
            }));
        }
    }

    let mut body = serde_json::json!({
        "model": model,
        "input": input,
    });
    if !transcript.system_prompt.is_empty() {
        body["instructions"] = serde_json::Value::String(transcript.system_prompt.clone());
    }
    if compat.supports_max_output_tokens.value
        && let Some(max_tokens) = max_tokens
    {
        body["max_output_tokens"] = serde_json::Value::from(max_tokens);
    }
    if !transcript.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(transcript.tools.clone());
    }
    if let Some(level) = options.reasoning_level
        && level.is_enabled()
    {
        body["reasoning"] = serde_json::json!({ "effort": level.as_str() });
    }
    if stream {
        body["stream"] = serde_json::Value::Bool(true);
    }
    merge_native_options_for_protocol(
        &mut body,
        &transcript.native_options,
        ApiProtocol::OpenAiResponses,
        false,
    )?;

    let mut extra_headers = Vec::new();
    if let Some(session_id) = options.session_id.as_deref().filter(|s| !s.is_empty()) {
        match compat.session_affinity_format.value {
            SessionAffinityFormat::OpenRouter => {
                extra_headers.push(("x-session-id".to_string(), session_id.to_string()));
            }
            SessionAffinityFormat::OpenAi => {
                extra_headers.push(("session_id".to_string(), session_id.to_string()));
                extra_headers.push(("x-client-request-id".to_string(), session_id.to_string()));
            }
            SessionAffinityFormat::OpenAiNosession => {
                extra_headers.push(("x-client-request-id".to_string(), session_id.to_string()));
            }
        }
    }

    Ok((body, extra_headers))
}

fn render_responses_tool_output(parts: &[NormalizedPart]) -> Result<serde_json::Value> {
    if !parts.iter().any(NormalizedPart::is_visual) {
        let joined: String = parts
            .iter()
            .filter_map(normalized_part_text)
            .collect::<Vec<_>>()
            .join("\n");
        let text = if joined.trim().is_empty() {
            "(no tool output)".to_string()
        } else {
            joined
        };
        return Ok(serde_json::Value::String(text));
    }
    let mut blocks = Vec::new();
    for part in parts {
        match part {
            NormalizedPart::Image { media_type, bytes } => {
                validate_image_part(media_type, bytes)?;
                blocks.push(serde_json::json!({
                    "type": "input_image",
                    "detail": "auto",
                    "image_url": format!("data:{media_type};base64,{}", base64_image_bytes(bytes)),
                }));
            }
            other => {
                if let Some(text) = normalized_part_text(other)
                    && !text.is_empty()
                {
                    blocks.push(serde_json::json!({
                        "type": "input_text",
                        "text": text,
                    }));
                }
            }
        }
    }
    Ok(serde_json::Value::Array(blocks))
}

fn project_anthropic_messages(
    compat: &ResolvedAnthropicMessagesCompat,
    api_version: &str,
    transcript: &NormalizedTranscript,
    model: &str,
    max_tokens: u64,
    stream: bool,
    options: &ReasoningRequestOptions,
) -> Result<(serde_json::Value, Vec<(String, String)>)> {
    let rules = AnthropicRuleSet::for_api_version(api_version);
    let mut messages = Vec::with_capacity(transcript.messages.len());

    for msg in &transcript.messages {
        if msg
            .parts
            .iter()
            .any(|p| matches!(p, NormalizedPart::ToolResult { .. }))
        {
            type TrailingErrorImages = (String, Vec<(String, std::sync::Arc<[u8]>)>);
            let mut blocks = Vec::new();
            let mut trailing_error_images: Vec<TrailingErrorImages> = Vec::new();
            for part in &msg.parts {
                if let NormalizedPart::ToolResult {
                    tool_call_id,
                    tool_name,
                    content,
                    is_error,
                } = part
                {
                    let rendered_content = if let Some(split) = split_error_tool_result_images(
                        tool_call_id,
                        tool_name.as_deref(),
                        content,
                        *is_error,
                    ) {
                        trailing_error_images.push((split.caption, split.images));
                        anthropic_normalized_content(&split.text_parts, compat)?
                    } else {
                        anthropic_normalized_content(content, compat)?
                    };
                    let mut tr = serde_json::json!({
                        "type": "tool_result",
                        "tool_use_id": tool_call_id,
                        "content": rendered_content,
                    });
                    if *is_error {
                        tr["is_error"] = serde_json::Value::Bool(true);
                    }
                    blocks.push(tr);
                }
            }
            for (caption, images) in trailing_error_images {
                blocks.push(serde_json::json!({ "type": "text", "text": caption }));
                for (media_type, bytes) in images {
                    validate_image_part(&media_type, &bytes)?;
                    blocks.push(serde_json::json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": media_type,
                            "data": base64_image_bytes(&bytes),
                        },
                    }));
                }
            }
            messages.push(serde_json::json!({
                "role": "user",
                "content": blocks,
            }));
        } else {
            messages.push(serde_json::json!({
                "role": msg.role,
                "content": anthropic_normalized_content(&msg.parts, compat)?,
            }));
        }
    }

    let mut body = serde_json::json!({
        "model": model,
        "max_tokens": max_tokens,
        "messages": messages,
    });
    if !transcript.system_prompt.is_empty() {
        body["system"] = serde_json::Value::String(transcript.system_prompt.clone());
    }
    if !transcript.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(transcript.tools.clone());
    }

    if let Some(level) = options.reasoning_level
        && level.is_enabled()
    {
        if compat.force_adaptive_thinking.value {
            body["thinking"] = serde_json::json!({ "type": "adaptive" });
            let effort = match level {
                ThinkingLevel::Minimal | ThinkingLevel::Low => "low",
                ThinkingLevel::Medium => "medium",
                ThinkingLevel::High => "high",
                ThinkingLevel::XHigh => "xhigh",
                ThinkingLevel::Max => "max",
                ThinkingLevel::Off => unreachable!(),
            };
            body["output_config"] = serde_json::json!({ "effort": effort });
        } else {
            let budget = options
                .explicit_thinking_budget
                .or_else(|| options.thinking_budgets.budget_for(level))
                .unwrap_or(1024);
            let clamped = clamp_thinking_budget_to_answer_room(budget, max_tokens).max(1024);
            if clamped < max_tokens {
                body["thinking"] = serde_json::json!({
                    "type": "enabled",
                    "budget_tokens": clamped,
                });
            }
        }
    }

    if stream {
        body["stream"] = serde_json::Value::Bool(true);
    }

    merge_native_options(
        &mut body,
        &transcript.native_options,
        rules.sampling_forbidden,
    )?;

    let mut extra_headers = Vec::new();
    if compat.send_session_affinity_headers.value
        && let Some(session_id) = options.session_id.as_deref().filter(|s| !s.is_empty())
    {
        extra_headers.push(("x-session-affinity".to_string(), session_id.to_string()));
    }

    Ok((body, extra_headers))
}

fn project_google_generative_ai(
    compat: &ResolvedGoogleGenerativeAiCompat,
    transcript: &NormalizedTranscript,
    max_tokens: Option<u64>,
    options: &ReasoningRequestOptions,
) -> Result<serde_json::Value> {
    let mut contents = Vec::with_capacity(transcript.messages.len());
    for msg in &transcript.messages {
        let role = match msg.role.as_str() {
            "assistant" | "model" => "model",
            _ => "user",
        };
        let mut parts = Vec::with_capacity(msg.parts.len());
        for part in &msg.parts {
            match part {
                NormalizedPart::Image { media_type, bytes } => {
                    validate_image_part(media_type, bytes)?;
                    parts.push(serde_json::json!({
                        "inlineData": {
                            "mimeType": media_type,
                            "data": base64_image_bytes(bytes),
                        }
                    }));
                }
                NormalizedPart::ToolCall {
                    name, arguments, ..
                } => {
                    parts.push(serde_json::json!({
                        "functionCall": {
                            "name": name,
                            "args": arguments,
                        }
                    }));
                }
                NormalizedPart::ToolResult {
                    tool_name, content, ..
                } => {
                    let text: String = content
                        .iter()
                        .filter_map(normalized_part_text)
                        .collect::<Vec<_>>()
                        .join("\n");
                    parts.push(serde_json::json!({
                        "functionResponse": {
                            "name": tool_name.as_deref().unwrap_or("tool"),
                            "response": { "result": text },
                        }
                    }));
                }
                NormalizedPart::Thinking { text, .. } => {
                    if !text.is_empty() {
                        parts.push(serde_json::json!({
                            "thought": true,
                            "text": text,
                        }));
                    }
                }
                other => {
                    if let Some(text) = normalized_part_text(other) {
                        parts.push(serde_json::json!({ "text": text }));
                    }
                }
            }
        }
        contents.push(serde_json::json!({
            "role": role,
            "parts": parts,
        }));
    }

    let mut generation_config = serde_json::json!({});
    if let Some(max_tokens) = max_tokens {
        generation_config["maxOutputTokens"] = serde_json::Value::from(max_tokens);
    }
    if compat.supports_thinking_config.value
        && let Some(level) = options.reasoning_level
    {
        let budget = if level.is_enabled() {
            options
                .explicit_thinking_budget
                .or_else(|| options.thinking_budgets.budget_for(level))
                .unwrap_or(2048)
        } else {
            0
        };
        generation_config["thinkingConfig"] = serde_json::json!({
            "thinkingBudget": budget,
            "includeThoughts": level.is_enabled(),
        });
    }

    let mut body = serde_json::json!({
        "contents": contents,
        "generationConfig": generation_config,
    });
    if compat.supports_system_instruction.value && !transcript.system_prompt.is_empty() {
        body["systemInstruction"] = serde_json::json!({
            "parts": [{ "text": transcript.system_prompt }],
        });
    }
    if !transcript.tools.is_empty() {
        body["tools"] = serde_json::Value::Array(transcript.tools.clone());
    }
    merge_native_options_for_protocol(
        &mut body,
        &transcript.native_options,
        ApiProtocol::GoogleGenerativeAi,
        false,
    )?;
    Ok(body)
}

/// Render [`InferencePart`]s for an OpenAI-compatible surface. Messages without
/// images keep the plain string form (including rich parts projected to text);
/// messages with an image carry ordered content parts.
#[cfg(test)]
pub(crate) fn openai_content(parts: &[InferencePart]) -> Result<serde_json::Value> {
    let normalized: Vec<NormalizedPart> = parts
        .iter()
        .map(NormalizedPart::from_inference_part)
        .collect();
    let refs: Vec<&NormalizedPart> = normalized.iter().collect();
    render_openai_parts(&refs)
}

fn render_openai_parts(parts: &[&NormalizedPart]) -> Result<serde_json::Value> {
    if !parts.iter().any(|p| p.is_visual()) {
        let mut text = String::new();
        for part in parts {
            if let Some(projected) = normalized_part_text(part) {
                text.push_str(&projected);
            }
        }
        return Ok(serde_json::Value::String(text));
    }
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        if let Some(text) = normalized_part_text(part) {
            blocks.push(serde_json::json!({ "type": "text", "text": text }));
        } else if let NormalizedPart::Image { media_type, bytes } = part {
            blocks.push(openai_image_url_block(media_type, bytes)?);
        } else if let NormalizedPart::Video { media_type, frames } = part {
            let frames = frames.iter().map(|frame| image_data_url(media_type, frame)).collect::<Result<Vec<_>>>()?;
            blocks.push(serde_json::json!({ "type": "video_url", "video_url": { "frames": frames } }));
        }
    }
    Ok(serde_json::Value::Array(blocks))
}

fn image_data_url(media_type: &str, bytes: &[u8]) -> Result<String> {
    validate_image_part(media_type, bytes)?;
    let mut url = String::with_capacity(13 + media_type.len() + bytes.len().div_ceil(3) * 4);
    url.push_str("data:");
    url.push_str(media_type);
    url.push_str(";base64,");
    base64::engine::general_purpose::STANDARD.encode_string(bytes, &mut url);
    Ok(url)
}

fn openai_image_url_block(media_type: &str, bytes: &[u8]) -> Result<serde_json::Value> {
    let url = image_data_url(media_type, bytes)?;
    let mut block = serde_json::json!({
        "type": "image_url",
        "image_url": {},
    });
    block["image_url"]["url"] = serde_json::Value::String(url);
    Ok(block)
}

fn normalized_part_text(part: &NormalizedPart) -> Option<Cow<'_, str>> {
    match part {
        NormalizedPart::Text { text } | NormalizedPart::Citation { text, .. } => {
            Some(Cow::Borrowed(text))
        }
        NormalizedPart::Document {
            source,
            media_type,
            title,
            ..
        } => Some(Cow::Owned(document_text(
            source,
            media_type.as_deref(),
            title.as_deref(),
        ))),
        NormalizedPart::SearchResult {
            source,
            title,
            content,
            ..
        } => Some(Cow::Owned(format!(
            "[{source}] {}\n{content}",
            title.as_deref().unwrap_or_default()
        ))),
        NormalizedPart::Image { .. }
        | NormalizedPart::Video { .. }
        | NormalizedPart::Thinking { .. }
        | NormalizedPart::ToolCall { .. }
        | NormalizedPart::ToolResult { .. } => None,
    }
}

fn anthropic_normalized_content(
    parts: &[NormalizedPart],
    compat: &ResolvedAnthropicMessagesCompat,
) -> Result<serde_json::Value> {
    let structured = parts
        .iter()
        .any(|part| !matches!(part, NormalizedPart::Text { .. }));
    if !structured {
        let text = parts
            .iter()
            .filter_map(|part| match part {
                NormalizedPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>();
        return Ok(serde_json::Value::String(text));
    }
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            NormalizedPart::Text { text } => blocks.push(serde_json::json!({
                "type": "text",
                "text": text,
            })),
            NormalizedPart::Image { media_type, bytes } => {
                validate_image_part(media_type, bytes)?;
                let mut block = serde_json::json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": media_type,
                    },
                });
                block["source"]["data"] = serde_json::Value::String(base64_image_bytes(bytes));
                blocks.push(block);
            }
            NormalizedPart::Video { .. } => {
                return Err(ProviderWireError::InvalidImagePart("this protocol has no video part".into()).into());
            }
            NormalizedPart::Document {
                source,
                media_type,
                title,
                citations_enabled,
            } => {
                let mut block = serde_json::json!({
                    "type": "document",
                    "source": {
                        "type": "text",
                        "data": source,
                    },
                });
                if let Some(media_type) = media_type {
                    block["source"]["media_type"] = serde_json::Value::String(media_type.clone());
                }
                if let Some(title) = title {
                    block["title"] = serde_json::Value::String(title.clone());
                }
                if *citations_enabled {
                    block["citations"] = serde_json::json!({ "enabled": true });
                }
                blocks.push(block);
            }
            NormalizedPart::Citation {
                text,
                cited_text,
                document_index,
                document_title,
            } => {
                let mut block = serde_json::json!({
                    "type": "text",
                    "text": text,
                });
                let mut citation = serde_json::json!({
                    "type": "char_location",
                    "cited_text": cited_text,
                });
                if let Some(index) = document_index {
                    citation["document_index"] = serde_json::Value::from(*index);
                }
                if let Some(title) = document_title {
                    citation["document_title"] = serde_json::Value::String(title.clone());
                }
                block["citations"] = serde_json::Value::Array(vec![citation]);
                blocks.push(block);
            }
            NormalizedPart::SearchResult {
                source,
                title,
                content,
                citations_enabled,
            } => {
                let mut block = serde_json::json!({
                    "type": "search_result",
                    "source": source,
                    "content": content,
                });
                if let Some(title) = title {
                    block["title"] = serde_json::Value::String(title.clone());
                }
                if *citations_enabled {
                    block["citations"] = serde_json::json!({ "enabled": true });
                }
                blocks.push(block);
            }
            NormalizedPart::Thinking {
                text, signature, ..
            } => {
                let has_sig = signature.as_deref().is_some_and(|s| !s.is_empty());
                if has_sig || compat.allow_empty_signature.value {
                    let mut block = serde_json::json!({
                        "type": "thinking",
                        "thinking": text,
                    });
                    if let Some(sig) = signature {
                        block["signature"] = serde_json::Value::String(sig.clone());
                    }
                    blocks.push(block);
                } else if !text.is_empty() {
                    blocks.push(serde_json::json!({
                        "type": "text",
                        "text": text,
                    }));
                }
            }
            NormalizedPart::ToolCall {
                id,
                name,
                arguments,
            } => {
                blocks.push(serde_json::json!({
                    "type": "tool_use",
                    "id": id,
                    "name": name,
                    "input": arguments,
                }));
            }
            NormalizedPart::ToolResult { .. } => {}
        }
    }
    Ok(serde_json::Value::Array(blocks))
}

/// Plain-text projection of a document block for transports without a native
/// document block.
pub(crate) fn document_text(
    source: &str,
    media_type: Option<&str>,
    title: Option<&str>,
) -> String {
    match (media_type, title) {
        (Some(media_type), Some(title)) => format!("[document {media_type}] {title} ({source})"),
        (Some(media_type), None) => format!("[document {media_type}] {source}"),
        (None, Some(title)) => format!("[document] {title} ({source})"),
        (None, None) => format!("[document] {source}"),
    }
}

/// Merge sealed `native_options` verbatim into a request body while rejecting
/// collisions with reserved envelope fields (and version-forbidden Anthropic
/// sampling fields).
pub(crate) fn merge_native_options(
    body: &mut serde_json::Value,
    options: &BTreeMap<String, serde_json::Value>,
    anthropic_sampling_forbidden: bool,
) -> Result<(), ProviderWireError> {
    merge_native_options_for_protocol(
        body,
        options,
        if anthropic_sampling_forbidden {
            ApiProtocol::AnthropicMessages
        } else {
            ApiProtocol::OpenAiCompletions
        },
        anthropic_sampling_forbidden,
    )
}

fn merge_native_options_for_protocol(
    body: &mut serde_json::Value,
    options: &BTreeMap<String, serde_json::Value>,
    protocol: ApiProtocol,
    anthropic_sampling_forbidden: bool,
) -> Result<(), ProviderWireError> {
    for key in options.keys() {
        let protocol_reserved = match protocol {
            ApiProtocol::OpenAiResponses => matches!(key.as_str(), "input" | "max_output_tokens"),
            ApiProtocol::GoogleGenerativeAi => matches!(key.as_str(), "contents"),
            ApiProtocol::OpenAiCompletions | ApiProtocol::AnthropicMessages => false,
        };
        if RESERVED_ENVELOPE_FIELDS.contains(&key.as_str()) || protocol_reserved {
            return Err(ProviderWireError::ReservedOption(key.clone()));
        }
        if anthropic_sampling_forbidden && FORBIDDEN_SAMPLING_KEYS.contains(&key.as_str()) {
            return Err(ProviderWireError::ForbiddenSampling(key.clone()));
        }
    }
    let object = body
        .as_object_mut()
        .ok_or_else(|| {
            ProviderWireError::MessageRule("provider request body must be a JSON object".into())
        })?;
    for (key, value) in options {
        if object.get(key).is_some_and(|existing| existing != value) {
            return Err(ProviderWireError::ReservedOption(key.clone()));
        }
    }
    for (key, value) in options {
        object.insert(key.clone(), value.clone());
    }
    Ok(())
}

#[cfg(test)]
mod unbounded_max_tokens_tests {
    use super::*;
    use crate::compat::ProviderAdapter;
    use crate::local_provider::LocalModelProvider;
    use crate::provider::AnthropicProvider;
    use crate::request::{InferenceMessage, InferencePayload};

    fn sample_payload(max_tokens: Option<u64>) -> InferencePayload {
        InferencePayload {
            system_prompt: "sys".into(),
            messages: vec![InferenceMessage::text("user", "hi")],
            max_tokens,
            tools: vec![],
            native_options: BTreeMap::new(),
        }
    }

    #[test]
    fn none_max_tokens_omits_openai_field_but_supplies_anthropic_fallback() {
        let local = LocalModelProvider::new("http://127.0.0.1:8000".into(), "m".into());
        let local_adapter = ProviderAdapter::for_profile(local.profile());
        let proj = local_adapter
            .project_request(&sample_payload(None), "m", false)
            .unwrap();
        assert!(proj.body.get("max_tokens").is_none());
        assert!(proj.body.get("max_completion_tokens").is_none());

        let proj_some = local_adapter
            .project_request(&sample_payload(Some(512)), "m", false)
            .unwrap();
        assert_eq!(proj_some.body["max_tokens"], 512);

        let anth = AnthropicProvider::new("test-key".into());
        let anth_adapter = ProviderAdapter::for_profile(anth.profile());
        let anth_proj = anth_adapter
            .project_request(&sample_payload(None), "claude", false)
            .unwrap();
        assert_eq!(anth_proj.body["max_tokens"], anth.profile().default_max_tokens);
    }
}

#[cfg(test)]
mod responses_hardening_tests {
    use super::*;
    use std::sync::Arc;

    use crate::compat::messages::{NormalizedMessage, NormalizedPart, NormalizedTranscript};
    use crate::compat::schema::{ApiProtocol, ResolvedOpenAiResponsesCompat, detect_openai_responses_compat};
    use crate::local_provider::LocalModelProvider;

    fn responses_compat() -> ResolvedOpenAiResponsesCompat {
        let profile = LocalModelProvider::new("https://api.openai.com".into(), "gpt-5".into())
            .profile()
            .clone()
            .with_api_protocol(ApiProtocol::OpenAiResponses);
        detect_openai_responses_compat(&profile)
    }

    fn minimal_png_bytes() -> Arc<[u8]> {
        Arc::from(vec![
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
            0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0, 0x90, 0x77, 0x53, 0xDE,
        ])
    }

    #[test]
    fn responses_mixed_tool_result_preserves_text_and_image_parts() -> Result<()> {
        let transcript = NormalizedTranscript {
            system_prompt: String::new(),
            messages: vec![
                NormalizedMessage {
                    role: "assistant".into(),
                    parts: vec![NormalizedPart::ToolCall {
                        id: "call_img_1".into(),
                        name: "screen_capture".into(),
                        arguments: serde_json::json!({"target": "main"}),
                    }],
                    reasoning_content: None,
                    origin: None,
                },
                NormalizedMessage {
                    role: "tool".into(),
                    parts: vec![
                        NormalizedPart::ToolResult {
                            tool_call_id: "call_img_1".into(),
                            tool_name: Some("screen_capture".into()),
                            content: vec![NormalizedPart::text("captured ok")],
                            is_error: false,
                        },
                        NormalizedPart::text("operator caption"),
                        NormalizedPart::image("image/png", minimal_png_bytes()),
                    ],
                    reasoning_content: None,
                    origin: None,
                },
            ],
            tools: Vec::new(),
            max_tokens: Some(1024),
            native_options: BTreeMap::new(),
        };

        let (body, _) = project_openai_responses(
            &responses_compat(),
            &transcript,
            "gpt-5",
            Some(1024),
            false,
            &ReasoningRequestOptions::default(),
        )?;
        let items = body["input"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("responses input array missing"))?;
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["type"], "function_call");
        assert_eq!(items[0]["call_id"], "call_img_1");
        assert_eq!(items[1]["type"], "function_call_output");
        assert_eq!(items[1]["call_id"], "call_img_1");
        assert_eq!(items[1]["output"], "captured ok");
        assert_eq!(items[2]["type"], "message");
        assert_eq!(items[2]["role"], "user");
        let content = items[2]["content"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("mixed message content array missing"))?;
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "input_text");
        assert_eq!(content[0]["text"], "operator caption");
        assert_eq!(content[1]["type"], "input_image");
        assert!(
            content[1]["image_url"]
                .as_str()
                .is_some_and(|u| u.starts_with("data:image/png;base64,"))
        );
        Ok(())
    }

    #[test]
    fn frames_of_a_film_go_out_as_one_video_block_in_their_order() -> Result<()> {
        let frame = |byte: u8| -> std::sync::Arc<[u8]> { std::sync::Arc::from([byte]) };
        let content = openai_content(&[InferencePart::text("see"),
            InferencePart::Video { media_type: "image/jpeg".into(), frames: vec![frame(1).into(), frame(2).into()] }])?;
        assert_eq!(content[1], serde_json::json!({"type": "video_url", "video_url": {"frames":
            ["data:image/jpeg;base64,AQ==", "data:image/jpeg;base64,Ag=="]}}));
        Ok(())
    }

    #[test]
    fn responses_linear_pairing_degrades_orphaned_and_duplicate_tool_items_to_text() -> Result<()> {
        let transcript = NormalizedTranscript {
            system_prompt: String::new(),
            messages: vec![
                // Orphaned ToolResult before any call + out-of-order early ToolResult for
                // call_paired (must degrade to text and not emit before function_call).
                NormalizedMessage {
                    role: "tool".into(),
                    parts: vec![
                        NormalizedPart::ToolResult {
                            tool_call_id: "call_orphan".into(),
                            tool_name: None,
                            content: vec![NormalizedPart::text("stale result")],
                            is_error: false,
                        },
                        NormalizedPart::ToolResult {
                            tool_call_id: "call_paired".into(),
                            tool_name: Some("read_file".into()),
                            content: vec![NormalizedPart::text("early stale result")],
                            is_error: false,
                        },
                    ],
                    reasoning_content: None,
                    origin: None,
                },
                // One paired call, one unpaired call, plus a malformed assistant-role
                // ToolCall + ToolResult pair that must NOT falsely pair in the pre-scan.
                NormalizedMessage {
                    role: "assistant".into(),
                    parts: vec![
                        NormalizedPart::ToolCall {
                            id: "call_paired".into(),
                            name: "read_file".into(),
                            arguments: serde_json::json!({"path": "a.rs"}),
                        },
                        NormalizedPart::ToolCall {
                            id: "call_unpaired".into(),
                            name: "pending_exec".into(),
                            arguments: serde_json::json!({"cmd": "ls"}),
                        },
                        NormalizedPart::ToolCall {
                            id: "call_asst_only".into(),
                            name: "self_tool".into(),
                            arguments: serde_json::json!({"k": 1}),
                        },
                        NormalizedPart::ToolResult {
                            tool_call_id: "call_asst_only".into(),
                            tool_name: Some("self_tool".into()),
                            content: vec![NormalizedPart::text("assistant role result")],
                            is_error: false,
                        },
                    ],
                    reasoning_content: None,
                    origin: None,
                },
                // Valid result followed by duplicate result for the same call_id.
                NormalizedMessage {
                    role: "tool".into(),
                    parts: vec![
                        NormalizedPart::ToolResult {
                            tool_call_id: "call_paired".into(),
                            tool_name: Some("read_file".into()),
                            content: vec![NormalizedPart::text("first output")],
                            is_error: false,
                        },
                        NormalizedPart::ToolResult {
                            tool_call_id: "call_paired".into(),
                            tool_name: Some("read_file".into()),
                            content: vec![NormalizedPart::text("duplicate output")],
                            is_error: false,
                        },
                    ],
                    reasoning_content: None,
                    origin: None,
                },
            ],
            tools: Vec::new(),
            max_tokens: Some(1024),
            native_options: BTreeMap::new(),
        };

        let (body, _) = project_openai_responses(
            &responses_compat(),
            &transcript,
            "gpt-5",
            Some(1024),
            false,
            &ReasoningRequestOptions::default(),
        )?;
        let items = body["input"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("responses input array missing"))?;

        let fc_ids: Vec<&str> = items
            .iter()
            .filter(|i| i["type"] == "function_call")
            .filter_map(|i| i["call_id"].as_str())
            .collect();
        let fco_ids: Vec<&str> = items
            .iter()
            .filter(|i| i["type"] == "function_call_output")
            .filter_map(|i| i["call_id"].as_str())
            .collect();
        assert_eq!(fc_ids, vec!["call_paired"]);
        assert_eq!(fco_ids, vec!["call_paired"]);
        let fc_pos = items
            .iter()
            .position(|i| i["type"] == "function_call" && i["call_id"] == "call_paired")
            .ok_or_else(|| anyhow::anyhow!("missing function_call"))?;
        let fco_pos = items
            .iter()
            .position(|i| i["type"] == "function_call_output" && i["call_id"] == "call_paired")
            .ok_or_else(|| anyhow::anyhow!("missing function_call_output"))?;
        assert!(fc_pos < fco_pos, "function_call must precede function_call_output");
        assert_eq!(items[fco_pos]["output"], "first output");

        let rendered = serde_json::to_string(items)?;
        assert!(rendered.contains("[orphaned tool result (call_id=call_orphan)]: stale result"));
        assert!(rendered.contains("[orphaned tool result (call_id=call_paired)]: early stale result"));
        assert!(rendered.contains("[unpaired tool call pending_exec (call_id=call_unpaired)]"));
        assert!(rendered.contains("[unpaired tool call self_tool (call_id=call_asst_only)]"));
        assert!(rendered.contains("[orphaned tool result (call_id=call_asst_only)]: assistant role result"));
        assert!(rendered.contains("[orphaned tool result (call_id=call_paired)]: duplicate output"));
        Ok(())
    }
}
