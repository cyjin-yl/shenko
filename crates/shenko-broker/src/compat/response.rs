//! Unified response and streaming event parsing with verbatim passthrough.
//!
//! Normalizes wire differences across OpenAI Completions, OpenAI Responses,
//! Anthropic Messages, and Google Generative AI while strictly preserving:
//!
//! * Verbatim `raw_response` (JSON body or joined raw SSE frames)
//! * Verbatim `reasoning` across both blocking and streaming paths (#409
//!   reasoning-only answer invariant)
//! * Verbatim provider response handles (`provider_response_id`),
//!   `reasoning_details`, `citations`, and `ratelimit_headers` (§13.7)
//! * Verbatim reported token counts: Shenko NEVER mutates or subtracts
//!   `cache_read_tokens` from `input_tokens`, and NEVER turns absent/invalid
//!   counters into `0` (§13.5).

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::anthropic_rules::ProviderCitation;
use crate::compat::schema::{ApiProtocol, ResolvedProviderCompat};
use crate::profile::ProviderProfile;
use crate::request::{InferenceResponse, ProviderToolCall, TokenUsage};
use crate::stream::{
    BoundedStreamPublisher, SseFrame, StreamEvent, StreamOutcome, StreamParseError,
};

/// Protocol-normalized stop reason alongside the verbatim wire `stop_reason`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalizedStopReason {
    Stop,
    Length,
    ToolUse,
    PauseTurn,
    Refusal,
    /// Unrecognized or absent stop reason: NEVER treated as a conclusive
    /// terminal outcome (`TerminationKind::Unknown`).
    Unknown(String),
}

impl NormalizedStopReason {
    /// Classify a verbatim wire stop reason for a protocol family.
    pub fn classify(protocol: ApiProtocol, raw: &str) -> Self {
        match protocol {
            ApiProtocol::AnthropicMessages => match raw {
                "end_turn" | "stop_sequence" => Self::Stop,
                "max_tokens" => Self::Length,
                "tool_use" => Self::ToolUse,
                "pause_turn" => Self::PauseTurn,
                "refusal" => Self::Refusal,
                other => Self::Unknown(other.to_string()),
            },
            ApiProtocol::OpenAiCompletions => match raw {
                "stop" | "end" | "end_turn" => Self::Stop,
                "length" => Self::Length,
                "tool_calls" | "function_call" => Self::ToolUse,
                "content_filter" => Self::Refusal,
                other => Self::Unknown(other.to_string()),
            },
            ApiProtocol::OpenAiResponses => match raw {
                "completed" | "stop" => Self::Stop,
                "incomplete" | "max_output_tokens" | "length" => Self::Length,
                "tool_calls" | "function_call" => Self::ToolUse,
                "content_filter" | "refusal" => Self::Refusal,
                other => Self::Unknown(other.to_string()),
            },
            ApiProtocol::GoogleGenerativeAi => match raw {
                "STOP" => Self::Stop,
                "MAX_TOKENS" => Self::Length,
                "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "SPII" | "BLOCKLIST" => {
                    Self::Refusal
                }
                other => Self::Unknown(other.to_string()),
            },
        }
    }

    /// True only when the provider reported a recognized terminal outcome.
    pub fn is_terminal(&self) -> bool {
        !matches!(self, Self::Unknown(_))
    }

    /// True when the generation hit its output token limit.
    pub fn is_length(&self) -> bool {
        matches!(self, Self::Length)
    }
}

/// One structured tool call extracted from a non-streaming response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParsedToolCall {
    pub id: String,
    pub name: String,
    /// Verbatim arguments JSON (string or object as reported by the backend).
    pub arguments: serde_json::Value,
}

/// Parsed response carrying both Shenko's [`InferenceResponse`] and verbatim
/// cross-provider metadata (handles, structured reasoning replay, tool calls,
/// normalized stop reason).
#[derive(Debug, Clone, PartialEq)]
pub struct ParsedResponse {
    pub response: InferenceResponse,
    pub normalized_stop_reason: NormalizedStopReason,
    /// Verbatim provider response/message identifier (`id`), if reported.
    pub provider_response_id: Option<String>,
    /// Verbatim model string echoed by the provider, if reported.
    pub provider_model: Option<String>,
    /// Verbatim structured `reasoning_details` array (e.g. OpenRouter /
    /// OpenAI-compat encrypted or summary replay objects).
    pub reasoning_details: Option<Vec<serde_json::Value>>,
    /// Non-streaming tool calls emitted by the provider.
    pub tool_calls: Vec<ParsedToolCall>,
}

/// Extract reasoning text and optional structured `reasoning_details` from an
/// OpenAI-compatible `message` or `delta` JSON object.
///
/// Mirrors `pi-ai/src/api/openai-completions.ts:159-199`: checks
/// `reasoning_content`, `reasoning`, `reasoning_text`, and `thinking` in
/// priority order and uses the FIRST non-empty string to avoid duplication on
/// proxies (e.g. chutes.ai) that populate multiple fields with identical text.
/// Also extracts verbatim `reasoning_details` text/summary when no scalar
/// field was present.
pub fn extract_openai_reasoning(
    container: &serde_json::Value,
) -> (Option<String>, Option<Vec<serde_json::Value>>) {
    let scalar = ["reasoning_content", "reasoning", "reasoning_text", "thinking"]
        .iter()
        .find_map(|field| {
            container
                .get(*field)
                .and_then(serde_json::Value::as_str)
                .filter(|text| !text.is_empty())
                .map(str::to_string)
        });

    let details = container
        .get("reasoning_details")
        .and_then(serde_json::Value::as_array)
        .filter(|items| !items.is_empty())
        .cloned();

    let text = scalar.or_else(|| {
        let items = details.as_ref()?;
        let mut combined = String::new();
        for item in items {
            if let Some(t) = item
                .get("text")
                .and_then(serde_json::Value::as_str)
                .or_else(|| item.get("summary").and_then(serde_json::Value::as_str))
            {
                combined.push_str(t);
            }
        }
        (!combined.is_empty()).then_some(combined)
    });

    (text, details)
}

/// Parse a non-streaming response body for any [`ApiProtocol`].
pub fn parse_response(
    protocol: ApiProtocol,
    raw_response: String,
    profile: Option<&ProviderProfile>,
    ratelimit_headers: Vec<(String, String)>,
) -> Result<ParsedResponse> {
    match protocol {
        ApiProtocol::OpenAiCompletions => {
            parse_openai_completions_response(raw_response, profile, ratelimit_headers)
        }
        ApiProtocol::OpenAiResponses => {
            parse_openai_responses_response(raw_response, ratelimit_headers)
        }
        ApiProtocol::AnthropicMessages => {
            parse_anthropic_messages_response(raw_response, ratelimit_headers)
        }
        ApiProtocol::GoogleGenerativeAi => {
            parse_google_generative_ai_response(raw_response, ratelimit_headers)
        }
    }
}

/// Parse a blocking OpenAI Chat Completions JSON response.
pub fn parse_openai_completions_response(
    raw_response: String,
    profile: Option<&ProviderProfile>,
    ratelimit_headers: Vec<(String, String)>,
) -> Result<ParsedResponse> {
    let raw: serde_json::Value = serde_json::from_str(&raw_response)?;
    let choice = raw
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first());
    let message = choice.and_then(|c| c.get("message"));

    let mut content = message
        .and_then(|m| m.get("content"))
        .and_then(extract_text_or_parts)
        .unwrap_or_default();

    let (mut reasoning, reasoning_details) = message
        .map(extract_openai_reasoning)
        .unwrap_or((None, None));
    if reasoning
        .as_deref()
        .is_none_or(|text| text.trim().is_empty())
        && let Some((thought, remainder)) =
            shenko_types::subject::split_leading_think_tag(&content)
    {
        reasoning = Some(thought);
        content = remainder;
    }

    let stop_reason = choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();

    let tool_calls: Vec<ParsedToolCall> = message
        .and_then(|m| m.get("tool_calls"))
        .and_then(serde_json::Value::as_array)
        .map(|calls| {
            calls
                .iter()
                .map(|call| {
                    let id = call
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let name = call
                        .pointer("/function/name")
                        .or_else(|| call.pointer("/custom/name"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string();
                    let arguments = call
                        .pointer("/function/arguments")
                        .or_else(|| call.pointer("/custom/input"))
                        .cloned()
                        .unwrap_or(serde_json::Value::Null);
                    ParsedToolCall {
                        id,
                        name,
                        arguments,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    let usage = parse_openai_completions_usage(&raw, choice, profile);
    let normalized_stop_reason =
        NormalizedStopReason::classify(ApiProtocol::OpenAiCompletions, &stop_reason);
    let provider_response_id = raw
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let provider_model = raw
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);

    let response_tool_calls = parsed_tool_calls_to_provider(&tool_calls);
    Ok(ParsedResponse {
        response: InferenceResponse {
            content,
            reasoning,
            stop_reason,
            raw_response,
            usage,
            ratelimit_headers,
            citations: Vec::new(),
            tool_calls: response_tool_calls,
        },
        normalized_stop_reason,
        provider_response_id,
        provider_model,
        reasoning_details,
        tool_calls,
    })
}

fn extract_text_or_parts(value: &serde_json::Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_string());
    }
    if let Some(parts) = value.as_array() {
        let mut combined = String::new();
        for part in parts {
            if let Some(t) = part.get("text").and_then(serde_json::Value::as_str) {
                combined.push_str(t);
            }
        }
        return Some(combined);
    }
    None
}

/// Read OpenAI-compatible usage counters while preserving Shenko's exact
/// verbatim counter contract (§13.5):
///
/// * `input_tokens` stays verbatim as reported (`prompt_tokens`).
/// * Missing or invalid fields stay `None`; explicit `0` stays `Some(0)`.
/// * When a `ProviderProfile` explicitly leaves `cache_read_tokens_path` unset
///   (e.g. `1Cat`, `NInfer`, `Strata`), cache-read counters are NOT guessed
///   from unmapped fields.
pub(crate) fn parse_openai_completions_usage(
    raw: &serde_json::Value,
    choice: Option<&serde_json::Value>,
    profile: Option<&ProviderProfile>,
) -> Option<TokenUsage> {
    let usage_obj = raw
        .get("usage")
        .filter(|v| v.is_object())
        .or_else(|| choice.and_then(|c| c.get("usage")).filter(|v| v.is_object()));

    if let Some(profile) = profile {
        let mut parsed = if raw.get("usage").is_some_and(serde_json::Value::is_object) {
            profile.read_usage(raw)
        } else if let Some(choice_obj) =
            choice.filter(|c| c.get("usage").is_some_and(serde_json::Value::is_object))
        {
            profile.read_usage(choice_obj)
        } else {
            profile.read_usage(raw)
        };
        let mapped_cache_read = profile.usage.cache_read_tokens_path.is_some();
        if let Some(u) = usage_obj.and_then(serde_json::Value::as_object) {
            if parsed.input_tokens.is_none() && profile.usage.input_tokens_path.is_none() {
                parsed.input_tokens = u.get("prompt_tokens").and_then(serde_json::Value::as_u64);
            }
            if parsed.output_tokens.is_none() && profile.usage.output_tokens_path.is_none() {
                parsed.output_tokens = u
                    .get("completion_tokens")
                    .and_then(serde_json::Value::as_u64);
            }
            if mapped_cache_read && parsed.cache_read_tokens.is_none() {
                parsed.cache_read_tokens = u
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .and_then(serde_json::Value::as_u64)
                    .or_else(|| {
                        u.get("prompt_cache_hit_tokens")
                            .and_then(serde_json::Value::as_u64)
                    })
                    .or_else(|| u.get("cached_tokens").and_then(serde_json::Value::as_u64));
            }
            if parsed.cache_write_tokens.is_none() && profile.usage.cache_write_tokens_path.is_none()
            {
                parsed.cache_write_tokens = u
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cache_write_tokens"))
                    .and_then(serde_json::Value::as_u64);
            }
            return Some(parsed);
        }
        let any_field = parsed.input_tokens.is_some()
            || parsed.output_tokens.is_some()
            || parsed.cache_read_tokens.is_some()
            || parsed.cache_write_tokens.is_some();
        return any_field.then_some(parsed);
    }

    let u = usage_obj?.as_object()?;
    Some(parse_openai_usage_object(u))
}

fn parse_openai_usage_object(u: &serde_json::Map<String, serde_json::Value>) -> TokenUsage {
    TokenUsage {
        input_tokens: u.get("prompt_tokens").and_then(serde_json::Value::as_u64),
        output_tokens: u
            .get("completion_tokens")
            .and_then(serde_json::Value::as_u64),
        cache_read_tokens: u
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cached_tokens"))
            .and_then(serde_json::Value::as_u64)
            .or_else(|| {
                u.get("prompt_cache_hit_tokens")
                    .and_then(serde_json::Value::as_u64)
            })
            .or_else(|| u.get("cached_tokens").and_then(serde_json::Value::as_u64)),
        cache_write_tokens: u
            .get("prompt_tokens_details")
            .and_then(|d| d.get("cache_write_tokens"))
            .and_then(serde_json::Value::as_u64),
    }
}

/// Parse a blocking OpenAI Responses API JSON response.
pub fn parse_openai_responses_response(
    raw_response: String,
    ratelimit_headers: Vec<(String, String)>,
) -> Result<ParsedResponse> {
    let raw: serde_json::Value = serde_json::from_str(&raw_response)?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();

    if let Some(items) = raw.get("output").and_then(serde_json::Value::as_array) {
        for item in items {
            match item.get("type").and_then(serde_json::Value::as_str) {
                Some("message") => {
                    if let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) {
                        for part in parts {
                            if matches!(
                                part.get("type").and_then(serde_json::Value::as_str),
                                Some("output_text" | "text")
                            ) && let Some(t) = part.get("text").and_then(serde_json::Value::as_str)
                            {
                                content.push_str(t);
                            }
                        }
                    }
                }
                Some("reasoning") => {
                    if let Some(summaries) =
                        item.get("summary").and_then(serde_json::Value::as_array)
                    {
                        for entry in summaries {
                            if let Some(t) = entry.get("text").and_then(serde_json::Value::as_str) {
                                reasoning.push_str(t);
                            }
                        }
                    }
                    if let Some(parts) = item.get("content").and_then(serde_json::Value::as_array) {
                        for part in parts {
                            if let Some(t) = part.get("text").and_then(serde_json::Value::as_str) {
                                reasoning.push_str(t);
                            }
                        }
                    }
                }
                Some("function_call") => {
                    tool_calls.push(ParsedToolCall {
                        id: item
                            .get("call_id")
                            .or_else(|| item.get("id"))
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: item
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        arguments: item
                            .get("arguments")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                    });
                }
                _ => {}
            }
        }
    }

    let status = raw
        .get("status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let stop_reason = if status == "incomplete" {
        raw.pointer("/incomplete_details/reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("incomplete")
            .to_string()
    } else if !tool_calls.is_empty() && status == "completed" {
        "tool_calls".to_string()
    } else {
        status.to_string()
    };

    let usage = raw.get("usage").and_then(serde_json::Value::as_object).map(|u| {
        TokenUsage {
            input_tokens: u.get("input_tokens").and_then(serde_json::Value::as_u64),
            output_tokens: u.get("output_tokens").and_then(serde_json::Value::as_u64),
            cache_read_tokens: u
                .get("input_tokens_details")
                .and_then(|d| d.get("cached_tokens"))
                .and_then(serde_json::Value::as_u64),
            cache_write_tokens: None,
        }
    });

    let normalized_stop_reason =
        NormalizedStopReason::classify(ApiProtocol::OpenAiResponses, &stop_reason);
    let provider_response_id = raw
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let provider_model = raw
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);

    let response_tool_calls = parsed_tool_calls_to_provider(&tool_calls);
    Ok(ParsedResponse {
        response: InferenceResponse {
            content,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            stop_reason,
            raw_response,
            usage,
            ratelimit_headers,
            citations: Vec::new(),
            tool_calls: response_tool_calls,
        },
        normalized_stop_reason,
        provider_response_id,
        provider_model,
        reasoning_details: None,
        tool_calls,
    })
}

/// Parse a blocking Anthropic Messages API JSON response.
pub fn parse_anthropic_messages_response(
    raw_response: String,
    ratelimit_headers: Vec<(String, String)>,
) -> Result<ParsedResponse> {
    let raw: serde_json::Value = serde_json::from_str(&raw_response)?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut citations = Vec::new();
    let mut tool_calls = Vec::new();

    if let Some(blocks) = raw.get("content").and_then(serde_json::Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(serde_json::Value::as_str) {
                Some("text") => {
                    if let Some(text) = block.get("text").and_then(serde_json::Value::as_str) {
                        content.push_str(text);
                    }
                    if let Some(items) = block.get("citations").and_then(serde_json::Value::as_array)
                    {
                        for citation in items {
                            citations.push(ProviderCitation {
                                text: citation
                                    .get("text")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                cited_text: citation
                                    .get("cited_text")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or_default()
                                    .to_string(),
                                document_index: citation
                                    .get("document_index")
                                    .and_then(serde_json::Value::as_u64)
                                    .map(|value| value as u32),
                                document_title: citation
                                    .get("document_title")
                                    .and_then(serde_json::Value::as_str)
                                    .map(str::to_string),
                            });
                        }
                    }
                }
                Some("tool_use") => {
                    tool_calls.push(ParsedToolCall {
                        id: block
                            .get("id")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        name: block
                            .get("name")
                            .and_then(serde_json::Value::as_str)
                            .unwrap_or_default()
                            .to_string(),
                        arguments: block
                            .get("input")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                    });
                }
                Some("thinking") => {
                    if let Some(text) = block.get("thinking").and_then(serde_json::Value::as_str) {
                        reasoning.push_str(text);
                    }
                }
                _ => {}
            }
        }
    }

    let stop_reason = raw
        .get("stop_reason")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();

    let usage = raw.get("usage").and_then(serde_json::Value::as_object).map(|u| {
        TokenUsage {
            input_tokens: u.get("input_tokens").and_then(serde_json::Value::as_u64),
            output_tokens: u.get("output_tokens").and_then(serde_json::Value::as_u64),
            cache_read_tokens: u
                .get("cache_read_input_tokens")
                .and_then(serde_json::Value::as_u64),
            cache_write_tokens: u
                .get("cache_creation_input_tokens")
                .and_then(serde_json::Value::as_u64),
        }
    });

    let normalized_stop_reason =
        NormalizedStopReason::classify(ApiProtocol::AnthropicMessages, &stop_reason);
    let provider_response_id = raw
        .get("id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let provider_model = raw
        .get("model")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);

    let response_tool_calls = parsed_tool_calls_to_provider(&tool_calls);
    Ok(ParsedResponse {
        response: InferenceResponse {
            content,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            stop_reason,
            raw_response,
            usage,
            ratelimit_headers,
            citations,
            tool_calls: response_tool_calls,
        },
        normalized_stop_reason,
        provider_response_id,
        provider_model,
        reasoning_details: None,
        tool_calls,
    })
}

/// Parse a blocking Google Generative AI JSON response.
pub fn parse_google_generative_ai_response(
    raw_response: String,
    ratelimit_headers: Vec<(String, String)>,
) -> Result<ParsedResponse> {
    let raw: serde_json::Value = serde_json::from_str(&raw_response)?;
    let candidate = raw
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|c| c.first());

    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();

    if let Some(parts) = candidate
        .and_then(|c| c.pointer("/content/parts"))
        .and_then(serde_json::Value::as_array)
    {
        for (idx, part) in parts.iter().enumerate() {
            if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                if part.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
                    reasoning.push_str(text);
                } else {
                    content.push_str(text);
                }
            }
            if let Some(fc) = part.get("functionCall") {
                tool_calls.push(ParsedToolCall {
                    id: fc
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("call_{idx}")),
                    name: fc
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    arguments: fc.get("args").cloned().unwrap_or(serde_json::Value::Null),
                });
            }
        }
    }

    let stop_reason = candidate
        .and_then(|c| c.get("finishReason"))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_string();

    let usage = raw
        .get("usageMetadata")
        .and_then(serde_json::Value::as_object)
        .map(|u| TokenUsage {
            input_tokens: u
                .get("promptTokenCount")
                .and_then(serde_json::Value::as_u64),
            output_tokens: u
                .get("candidatesTokenCount")
                .and_then(serde_json::Value::as_u64),
            cache_read_tokens: u
                .get("cachedContentTokenCount")
                .and_then(serde_json::Value::as_u64),
            cache_write_tokens: None,
        });

    let normalized_stop_reason =
        NormalizedStopReason::classify(ApiProtocol::GoogleGenerativeAi, &stop_reason);
    let provider_response_id = raw
        .get("responseId")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);
    let provider_model = raw
        .get("modelVersion")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string);

    let response_tool_calls = parsed_tool_calls_to_provider(&tool_calls);
    Ok(ParsedResponse {
        response: InferenceResponse {
            content,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            stop_reason,
            raw_response,
            usage,
            ratelimit_headers,
            citations: Vec::new(),
            tool_calls: response_tool_calls,
        },
        normalized_stop_reason,
        provider_response_id,
        provider_model,
        reasoning_details: None,
        tool_calls,
    })
}

/// Dispatch one decoded SSE frame to the parser of `protocol`.
pub fn parse_stream_frame(
    protocol: ApiProtocol,
    frame: &SseFrame,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    parse_stream_frame_with_profile(protocol, frame, None)
}

/// Dispatch one decoded SSE frame to the parser of `protocol`, honoring an
/// optional [`ProviderProfile`] usage schema (e.g., keeping `cache_read_tokens`
/// unset on backends whose profile leaves `cache_read_tokens_path` unmapped).
pub fn parse_stream_frame_with_profile(
    protocol: ApiProtocol,
    frame: &SseFrame,
    profile: Option<&ProviderProfile>,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    match protocol {
        ApiProtocol::OpenAiCompletions => parse_openai_completions_frame_with_profile(frame, profile),
        ApiProtocol::OpenAiResponses => parse_openai_responses_frame(frame),
        ApiProtocol::AnthropicMessages => parse_anthropic_messages_frame(frame),
        ApiProtocol::GoogleGenerativeAi => parse_google_generative_ai_frame(frame),
    }
}

/// Parse one OpenAI-compatible Chat Completions SSE frame.
pub fn parse_openai_completions_frame(
    frame: &SseFrame,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    parse_openai_completions_frame_with_profile(frame, None)
}

/// Parse one OpenAI-compatible Chat Completions SSE frame with optional
/// profile-aware usage mapping.
pub fn parse_openai_completions_frame_with_profile(
    frame: &SseFrame,
    profile: Option<&ProviderProfile>,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    if frame.data.trim() == "[DONE]" {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(&frame.data)
        .map_err(|error| StreamParseError::InvalidJson(error.to_string()))?;

    // Some proxies (OpenRouter, vLLM, LiteLLM) emit inline error frames on an
    // HTTP 200 SSE stream; surface them verbatim rather than swallowing them.
    if let Some(error) = value.get("error").filter(|v| !v.is_null()) {
        let detail = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        return Err(StreamParseError::ProviderError(detail));
    }

    let mut events = Vec::new();
    let choice = value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .and_then(|choices| choices.first());

    if let Some(usage) = parse_openai_completions_usage(&value, choice, profile) {
        events.push(StreamEvent::Usage { usage });
    }

    let Some(choice) = choice else {
        return Ok(events);
    };

    if let Some(delta) = choice.get("delta") {
        // Extract visible text delta.
        if let Some(text) = delta.get("content").and_then(serde_json::Value::as_str)
            && !text.is_empty()
        {
            events.push(StreamEvent::TextDelta {
                text: text.to_string(),
            });
        }
        // Extract native reasoning delta (`reasoning_content` / `reasoning` /
        // `reasoning_text` / `reasoning_details`) without duplicating when a
        // proxy populates multiple fields.
        let (reasoning_text, _) = extract_openai_reasoning(delta);
        if let Some(text) = reasoning_text {
            events.push(StreamEvent::ReasoningDelta { text });
        }
        // Extract tool call deltas (function or grammar custom tool calls).
        if let Some(calls) = delta
            .get("tool_calls")
            .and_then(serde_json::Value::as_array)
        {
            for call in calls {
                let index = call
                    .get("index")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0) as u32;
                let id = call.get("id").and_then(serde_json::Value::as_str);
                let name = call
                    .pointer("/function/name")
                    .or_else(|| call.pointer("/custom/name"))
                    .and_then(serde_json::Value::as_str);
                if id.is_some() || name.is_some() {
                    events.push(StreamEvent::ToolUseStart {
                        index,
                        id: id.unwrap_or_default().to_string(),
                        name: name.unwrap_or_default().to_string(),
                    });
                }
                if let Some(arguments) = call
                    .pointer("/function/arguments")
                    .or_else(|| call.pointer("/custom/input"))
                    .and_then(serde_json::Value::as_str)
                    && !arguments.is_empty()
                {
                    events.push(StreamEvent::ToolUseDelta {
                        index,
                        partial_json: arguments.to_string(),
                    });
                }
            }
        }
    }

    if let Some(finish) = choice
        .get("finish_reason")
        .and_then(serde_json::Value::as_str)
    {
        events.push(StreamEvent::MessageStop {
            stop_reason: finish.to_string(),
        });
    }

    Ok(events)
}

/// Parse one OpenAI Responses API SSE frame.
pub fn parse_openai_responses_frame(
    frame: &SseFrame,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    if frame.data.trim() == "[DONE]" {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(&frame.data)
        .map_err(|error| StreamParseError::InvalidJson(error.to_string()))?;
    let event_type = frame
        .event
        .as_deref()
        .or_else(|| value.get("type").and_then(serde_json::Value::as_str))
        .unwrap_or_default();

    match event_type {
        "response.output_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str)
                && !delta.is_empty()
            {
                return Ok(vec![StreamEvent::TextDelta {
                    text: delta.to_string(),
                }]);
            }
            Ok(Vec::new())
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str)
                && !delta.is_empty()
            {
                return Ok(vec![StreamEvent::ReasoningDelta {
                    text: delta.to_string(),
                }]);
            }
            Ok(Vec::new())
        }
        "response.output_item.added" => {
            let index = value
                .get("output_index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            let Some(item) = value.get("item") else {
                return Ok(Vec::new());
            };
            if item.get("type").and_then(serde_json::Value::as_str) == Some("function_call") {
                return Ok(vec![StreamEvent::ToolUseStart {
                    index,
                    id: item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: item
                        .get("name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }]);
            }
            Ok(Vec::new())
        }
        "response.function_call_arguments.delta" => {
            let index = value
                .get("output_index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            if let Some(delta) = value.get("delta").and_then(serde_json::Value::as_str)
                && !delta.is_empty()
            {
                return Ok(vec![StreamEvent::ToolUseDelta {
                    index,
                    partial_json: delta.to_string(),
                }]);
            }
            Ok(Vec::new())
        }
        "response.output_item.done" => {
            let index = value
                .get("output_index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            if value.pointer("/item/type").and_then(serde_json::Value::as_str)
                == Some("function_call")
            {
                return Ok(vec![StreamEvent::ToolUseStop { index }]);
            }
            Ok(Vec::new())
        }
        "response.completed" | "response.incomplete" => {
            let mut events = Vec::new();
            let response = value.get("response");
            if let Some(usage) = response
                .and_then(|r| r.get("usage"))
                .and_then(serde_json::Value::as_object)
            {
                events.push(StreamEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: usage.get("input_tokens").and_then(serde_json::Value::as_u64),
                        output_tokens: usage
                            .get("output_tokens")
                            .and_then(serde_json::Value::as_u64),
                        cache_read_tokens: usage
                            .get("input_tokens_details")
                            .and_then(|d| d.get("cached_tokens"))
                            .and_then(serde_json::Value::as_u64),
                        cache_write_tokens: None,
                    },
                });
            }
            let stop_reason = if event_type == "response.incomplete" {
                response
                    .and_then(|r| r.pointer("/incomplete_details/reason"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("incomplete")
                    .to_string()
            } else {
                "completed".to_string()
            };
            events.push(StreamEvent::MessageStop { stop_reason });
            Ok(events)
        }
        "response.failed" | "error" => {
            let detail = value
                .pointer("/response/error/message")
                .or_else(|| value.pointer("/error/message"))
                .or_else(|| value.get("message"))
                .and_then(serde_json::Value::as_str)
                .unwrap_or("provider stream error")
                .to_string();
            Err(StreamParseError::ProviderError(detail))
        }
        _ => Ok(Vec::new()),
    }
}

/// Parse one Anthropic Messages SSE frame.
pub fn parse_anthropic_messages_frame(
    frame: &SseFrame,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    if frame.event.as_deref() == Some("ping") {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(&frame.data)
        .map_err(|error| StreamParseError::InvalidJson(error.to_string()))?;
    let name = frame
        .event
        .as_deref()
        .or_else(|| value.get("type").and_then(serde_json::Value::as_str))
        .unwrap_or_default();
    if name == "ping" {
        return Ok(Vec::new());
    }

    match name {
        "message_start" => {
            let usage = value
                .pointer("/message/usage")
                .map(|usage| TokenUsage {
                    input_tokens: usage.get("input_tokens").and_then(serde_json::Value::as_u64),
                    output_tokens: usage
                        .get("output_tokens")
                        .and_then(serde_json::Value::as_u64),
                    cache_read_tokens: usage
                        .get("cache_read_input_tokens")
                        .and_then(serde_json::Value::as_u64),
                    cache_write_tokens: usage
                        .get("cache_creation_input_tokens")
                        .and_then(serde_json::Value::as_u64),
                })
                .unwrap_or(TokenUsage {
                    input_tokens: None,
                    output_tokens: None,
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                });
            Ok(vec![StreamEvent::Usage { usage }])
        }
        "content_block_start" => {
            let index = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            let block = value.get("content_block");
            let kind = block
                .and_then(|block| block.get("type"))
                .and_then(serde_json::Value::as_str);
            match kind {
                Some("tool_use") => Ok(vec![StreamEvent::ToolUseStart {
                    index,
                    id: block
                        .and_then(|block| block.get("id"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                    name: block
                        .and_then(|block| block.get("name"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }]),
                _ => Ok(Vec::new()),
            }
        }
        "content_block_delta" => {
            let index = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            let delta = value.get("delta");
            let kind = delta
                .and_then(|delta| delta.get("type"))
                .and_then(serde_json::Value::as_str);
            match kind {
                Some("text_delta") => Ok(vec![StreamEvent::TextDelta {
                    text: delta
                        .and_then(|delta| delta.get("text"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }]),
                Some("input_json_delta") => Ok(vec![StreamEvent::ToolUseDelta {
                    index,
                    partial_json: delta
                        .and_then(|delta| delta.get("partial_json"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }]),
                Some("thinking_delta") => Ok(vec![StreamEvent::ReasoningDelta {
                    text: delta
                        .and_then(|delta| delta.get("thinking"))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or_default()
                        .to_string(),
                }]),
                _ => Ok(Vec::new()),
            }
        }
        "content_block_stop" => {
            let index = value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0) as u32;
            Ok(vec![StreamEvent::ToolUseStop { index }])
        }
        "message_delta" => {
            let stop_reason = value
                .pointer("/delta/stop_reason")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string();
            let mut events = Vec::new();
            if let Some(usage) = value.get("usage") {
                events.push(StreamEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: usage.get("input_tokens").and_then(serde_json::Value::as_u64),
                        output_tokens: usage
                            .get("output_tokens")
                            .and_then(serde_json::Value::as_u64),
                        cache_read_tokens: usage
                            .get("cache_read_input_tokens")
                            .and_then(serde_json::Value::as_u64),
                        cache_write_tokens: usage
                            .get("cache_creation_input_tokens")
                            .and_then(serde_json::Value::as_u64),
                    },
                });
            }
            events.push(StreamEvent::MessageStop { stop_reason });
            Ok(events)
        }
        "message_stop" => Ok(vec![StreamEvent::MessageStop {
            stop_reason: String::new(),
        }]),
        "error" => {
            let detail = value
                .pointer("/error/message")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("provider stream error")
                .to_string();
            Err(StreamParseError::ProviderError(detail))
        }
        _ => Ok(Vec::new()),
    }
}

/// Parse one Google Generative AI SSE frame.
pub fn parse_google_generative_ai_frame(
    frame: &SseFrame,
) -> Result<Vec<StreamEvent>, StreamParseError> {
    if frame.data.trim() == "[DONE]" {
        return Ok(Vec::new());
    }
    let value: serde_json::Value = serde_json::from_str(&frame.data)
        .map_err(|error| StreamParseError::InvalidJson(error.to_string()))?;

    if let Some(error) = value.get("error").filter(|v| !v.is_null()) {
        let detail = error
            .get("message")
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| error.to_string());
        return Err(StreamParseError::ProviderError(detail));
    }

    let mut events = Vec::new();
    if let Some(usage) = value
        .get("usageMetadata")
        .and_then(serde_json::Value::as_object)
    {
        events.push(StreamEvent::Usage {
            usage: TokenUsage {
                input_tokens: usage
                    .get("promptTokenCount")
                    .and_then(serde_json::Value::as_u64),
                output_tokens: usage
                    .get("candidatesTokenCount")
                    .and_then(serde_json::Value::as_u64),
                cache_read_tokens: usage
                    .get("cachedContentTokenCount")
                    .and_then(serde_json::Value::as_u64),
                cache_write_tokens: None,
            },
        });
    }

    let Some(candidate) = value
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|c| c.first())
    else {
        return Ok(events);
    };

    if let Some(parts) = candidate
        .pointer("/content/parts")
        .and_then(serde_json::Value::as_array)
    {
        for (idx, part) in parts.iter().enumerate() {
            if let Some(text) = part.get("text").and_then(serde_json::Value::as_str)
                && !text.is_empty()
            {
                if part.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
                    events.push(StreamEvent::ReasoningDelta {
                        text: text.to_string(),
                    });
                } else {
                    events.push(StreamEvent::TextDelta {
                        text: text.to_string(),
                    });
                }
            }
            if let Some(fc) = part.get("functionCall") {
                let index = idx as u32;
                let id = fc
                    .get("id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("call_{idx}"));
                let name = fc
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                events.push(StreamEvent::ToolUseStart { index, id, name });
                if let Some(args) = fc.get("args") {
                    events.push(StreamEvent::ToolUseDelta {
                        index,
                        partial_json: args.to_string(),
                    });
                }
                events.push(StreamEvent::ToolUseStop { index });
            }
        }
    }

    if let Some(finish) = candidate
        .get("finishReason")
        .and_then(serde_json::Value::as_str)
    {
        events.push(StreamEvent::MessageStop {
            stop_reason: finish.to_string(),
        });
    }

    Ok(events)
}

/// Incremental leading `<think>...</think>` splitter for OpenAI-compatible
/// streams that omit native reasoning fields. Keeps live `StreamEvent`
/// publication strictly byte-for-byte consistent with `split_leading_think_tag`.
enum LeadingThinkState {
    /// Examining initial bytes to decide if they match optional blank lines +
    /// at most 3 spaces + `<think>`.
    MatchingPrefix { raw_buf: String },
    /// Matched opening `<think>` (whose prefix ends at `open_prefix_len`);
    /// buffering until `</think>` or EOF.
    InsideThink { raw_buf: String, open_prefix_len: usize },
    /// Closed a non-empty leading `<think>...</think>` and emitted
    /// `ReasoningDelta`; stripping leading `\r`/`\n` before visible prose.
    StripLeadingNewlines,
    /// Decided: forward every subsequent `TextDelta` directly with zero buffering.
    Passthrough,
}

impl LeadingThinkState {
    fn for_protocol(protocol: ApiProtocol) -> Self {
        if protocol == ApiProtocol::OpenAiCompletions {
            Self::MatchingPrefix {
                raw_buf: String::new(),
            }
        } else {
            Self::Passthrough
        }
    }

    /// Scan `raw_buf` with the exact same leading whitespace rule as
    /// `shenko_types::subject::split_leading_think_tag`.
    fn scan_leading_prefix(raw: &str) -> Option<usize> {
        let mut spaces_on_line = 0usize;
        for (pos, ch) in raw.char_indices() {
            match ch {
                '\r' | '\n' => {
                    spaces_on_line = 0;
                }
                ' ' if spaces_on_line < 3 => {
                    spaces_on_line += 1;
                }
                _ => {
                    return Some(pos);
                }
            }
        }
        None
    }

    /// Called when non-whitespace native reasoning arrives on the stream:
    /// native reasoning always wins over `<think>` tag fallback.
    fn disable_for_native_reasoning(&mut self) -> Vec<StreamEvent> {
        let flushed = match std::mem::replace(self, Self::Passthrough) {
            Self::MatchingPrefix { raw_buf } | Self::InsideThink { raw_buf, .. } => raw_buf,
            Self::StripLeadingNewlines | Self::Passthrough => String::new(),
        };
        if flushed.is_empty() {
            Vec::new()
        } else {
            vec![StreamEvent::TextDelta { text: flushed }]
        }
    }

    /// Feed a `TextDelta` chunk and return zero or more emitted `StreamEvent`s
    /// (`ReasoningDelta` / `TextDelta`) that are safe to publish immediately.
    fn push_text(&mut self, delta: &str) -> Vec<StreamEvent> {
        if delta.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        match self {
            Self::Passthrough => {
                out.push(StreamEvent::TextDelta {
                    text: delta.to_string(),
                });
            }
            Self::StripLeadingNewlines => {
                let rest = delta.trim_start_matches(['\r', '\n']);
                if !rest.is_empty() {
                    *self = Self::Passthrough;
                    out.push(StreamEvent::TextDelta {
                        text: rest.to_string(),
                    });
                }
            }
            Self::MatchingPrefix { raw_buf } => {
                raw_buf.push_str(delta);
                let Some(idx) = Self::scan_leading_prefix(raw_buf) else {
                    // Only allowed leading blank lines / <=3 spaces so far.
                    return out;
                };
                let rest = &raw_buf[idx..];
                if rest.starts_with("<think>") {
                    let open_prefix_len = idx + "<think>".len();
                    let buf = std::mem::take(raw_buf);
                    *self = Self::InsideThink {
                        raw_buf: buf,
                        open_prefix_len,
                    };
                    self.try_close_think(open_prefix_len, &mut out);
                } else if "<think>".starts_with(rest) {
                    // Ambiguous prefix like `<` or `<thi`; keep buffering.
                } else {
                    let flushed = std::mem::take(raw_buf);
                    *self = Self::Passthrough;
                    out.push(StreamEvent::TextDelta { text: flushed });
                }
            }
            Self::InsideThink {
                raw_buf,
                open_prefix_len,
            } => {
                let prev_len = raw_buf.len();
                let open_len = *open_prefix_len;
                raw_buf.push_str(delta);
                let search_from = prev_len
                    .saturating_sub("</think>".len() - 1)
                    .max(open_len);
                let search_from = raw_buf.floor_char_boundary(search_from);
                self.try_close_think(search_from, &mut out);
            }
        }
        out
    }

    fn try_close_think(&mut self, search_from: usize, out: &mut Vec<StreamEvent>) {
        let Self::InsideThink {
            raw_buf,
            open_prefix_len,
        } = self
        else {
            return;
        };
        let open_len = *open_prefix_len;
        let start = search_from.max(open_len);
        let Some(rel_close) = raw_buf[start..].find("</think>") else {
            return;
        };
        let close_abs = start + rel_close;
        let thought = raw_buf[open_len..close_abs].trim();
        if thought.is_empty() {
            // Empty `<think></think>` is never treated as reasoning: flush all
            // raw bytes verbatim as visible prose and switch to passthrough.
            let flushed = std::mem::take(raw_buf);
            *self = Self::Passthrough;
            out.push(StreamEvent::TextDelta { text: flushed });
            return;
        }
        let thought_owned = thought.to_string();
        let after_close = raw_buf[close_abs + "</think>".len()..].to_string();
        *self = Self::StripLeadingNewlines;
        out.push(StreamEvent::ReasoningDelta {
            text: thought_owned,
        });
        if !after_close.is_empty() {
            out.extend(self.push_text(&after_close));
        }
    }

    /// Flush any undecided prefix or unclosed `<think>` at stream EOF verbatim
    /// as visible prose so live output and final `response.content` match.
    fn finish(&mut self) -> Option<String> {
        let flushed = match std::mem::replace(self, Self::Passthrough) {
            Self::MatchingPrefix { raw_buf } | Self::InsideThink { raw_buf, .. } => raw_buf,
            Self::StripLeadingNewlines | Self::Passthrough => String::new(),
        };
        (!flushed.is_empty()).then_some(flushed)
    }
}

/// Shared SSE stream accumulator used across `LocalModelProvider`,
/// `NativeBackendProvider`, and `AnthropicProvider`.
///
/// Guarantees:
/// * Identical handling of `TextDelta`, `ReasoningDelta`, `ToolUseStart`,
///   `MessageStop`, and incremental `Usage` merging across every provider.
/// * Verbatim retention of every raw SSE frame and verbatim `reasoning` text
///   (#409 reasoning-only answer invariant).
/// * `supports_finish_reason == false` infers `"tool_calls"` or `"stop"` on
///   clean EOF; when `true` (default), an absent stop reason stays empty so
///   Shenko's broker classifies truncated streams as `TerminationKind::Unknown`.
pub struct StreamAccumulator {
    protocol: ApiProtocol,
    profile: Option<ProviderProfile>,
    supports_finish_reason: bool,
    think_filter: LeadingThinkState,
    raw_frames: Vec<String>,
    content: String,
    reasoning: String,
    stop_reason: String,
    usage: Option<TokenUsage>,
    citations: Vec<ProviderCitation>,
    tool_calls: std::collections::BTreeMap<u32, ProviderToolCall>,
    saw_tool_calls: bool,
    events: u64,
    batches: u64,
}

impl StreamAccumulator {
    pub fn new(compat: &ResolvedProviderCompat) -> Self {
        Self::with_optional_profile(None, compat)
    }

    pub fn for_profile(profile: &ProviderProfile, compat: &ResolvedProviderCompat) -> Self {
        Self::with_optional_profile(Some(profile.clone()), compat)
    }

    fn with_optional_profile(
        profile: Option<ProviderProfile>,
        compat: &ResolvedProviderCompat,
    ) -> Self {
        let protocol = compat.protocol();
        Self {
            protocol,
            profile,
            supports_finish_reason: compat.supports_finish_reason(),
            think_filter: LeadingThinkState::for_protocol(protocol),
            raw_frames: Vec::new(),
            content: String::new(),
            reasoning: String::new(),
            stop_reason: String::new(),
            usage: None,
            citations: Vec::new(),
            tool_calls: std::collections::BTreeMap::new(),
            saw_tool_calls: false,
            events: 0,
            batches: 0,
        }
    }

    fn emit_filtered_event(
        &mut self,
        event: StreamEvent,
        publisher: &BoundedStreamPublisher,
        now_ms: i64,
    ) -> Result<()> {
        match &event {
            StreamEvent::TextDelta { text } => self.content.push_str(text),
            StreamEvent::ReasoningDelta { text } => self.reasoning.push_str(text),
            _ => {}
        }
        publisher.push(event, now_ms)?;
        self.batches += 1;
        Ok(())
    }

    /// Feed one decoded SSE frame, publish its normalized events to `publisher`,
    /// and retain its verbatim raw payload. Returns true when the model produced output.
    pub fn push_frame(
        &mut self,
        frame: &SseFrame,
        publisher: &BoundedStreamPublisher,
        now_ms: i64,
    ) -> Result<bool> {
        let mut progressed = false;
        self.raw_frames.push(frame.data.clone());
        self.capture_anthropic_citation_delta(frame);
        for event in parse_stream_frame_with_profile(self.protocol, frame, self.profile.as_ref())? {
            self.events += 1;
            match event {
                StreamEvent::TextDelta { text } => {
                    progressed |= !text.is_empty();
                    let emitted = self.think_filter.push_text(&text);
                    for out_event in emitted {
                        self.emit_filtered_event(out_event, publisher, now_ms)?;
                    }
                    continue;
                }
                StreamEvent::ReasoningDelta { text } => {
                    progressed |= !text.is_empty();
                    self.reasoning.push_str(&text);
                    if !self.reasoning.trim().is_empty() {
                        let flushed = self.think_filter.disable_for_native_reasoning();
                        for out_event in flushed {
                            self.emit_filtered_event(out_event, publisher, now_ms)?;
                        }
                    }
                    publisher.push(StreamEvent::ReasoningDelta { text }, now_ms)?;
                    self.batches += 1;
                    continue;
                }
                StreamEvent::ToolUseStart {
                    index,
                    ref id,
                    ref name,
                } => {
                    self.saw_tool_calls = true;
                    let entry = self.tool_calls.entry(index).or_insert_with(|| ProviderToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                    progressed |= (!id.is_empty() && entry.id != *id) || (!name.is_empty() && entry.name != *name);
                    if !id.is_empty() {
                        entry.id = id.clone();
                    }
                    if !name.is_empty() {
                        entry.name = name.clone();
                    }
                }
                StreamEvent::ToolUseDelta {
                    index,
                    ref partial_json,
                } => {
                    self.saw_tool_calls = true;
                    let entry = self.tool_calls.entry(index).or_insert_with(|| ProviderToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    });
                    progressed |= !partial_json.is_empty();
                    entry.arguments.push_str(partial_json);
                }
                StreamEvent::MessageStop { ref stop_reason } => {
                    if !stop_reason.is_empty() {
                        self.stop_reason = stop_reason.clone();
                    }
                }
                StreamEvent::Usage { usage: ref reported } => {
                    self.usage = Some(merge_usage(self.usage.as_ref(), reported));
                }
                _ => {}
            }
            publisher.push(event, now_ms)?;
            self.batches += 1;
        }
        Ok(progressed)
    }

    /// Flush any buffered undecided leading prefix or unclosed `<think>` tag
    /// to `publisher` and `self.content` at stream EOF so live published text
    /// matches the final `response.content` byte-for-byte.
    pub fn flush_pending(
        &mut self,
        publisher: &BoundedStreamPublisher,
        now_ms: i64,
    ) -> Result<()> {
        if let Some(text) = self.think_filter.finish() {
            self.emit_filtered_event(StreamEvent::TextDelta { text }, publisher, now_ms)?;
        }
        Ok(())
    }

    fn capture_anthropic_citation_delta(&mut self, frame: &SseFrame) {
        if self.protocol != ApiProtocol::AnthropicMessages {
            return;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&frame.data) else {
            return;
        };
        if value.pointer("/delta/type").and_then(serde_json::Value::as_str)
            != Some("citations_delta")
        {
            return;
        }
        if let Some(citation) = value.pointer("/delta/citation") {
            self.citations.push(ProviderCitation {
                text: citation
                    .get("text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                cited_text: citation
                    .get("cited_text")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string(),
                document_index: citation
                    .get("document_index")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| v as u32),
                document_title: citation
                    .get("document_title")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_string),
            });
        }
    }

    /// Finalize the stream into a [`StreamOutcome`].
    pub fn finish(mut self, ratelimit_headers: Vec<(String, String)>) -> StreamOutcome {
        if let Some(text) = self.think_filter.finish() {
            self.content.push_str(&text);
        }
        if self.stop_reason.is_empty() && !self.supports_finish_reason {
            self.stop_reason = if self.saw_tool_calls {
                "tool_calls".to_string()
            } else {
                "stop".to_string()
            };
        }
        StreamOutcome {
            response: InferenceResponse {
                content: self.content,
                reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
                stop_reason: self.stop_reason,
                raw_response: self.raw_frames.join("\n"),
                usage: self.usage,
                ratelimit_headers,
                citations: self.citations,
                tool_calls: self.tool_calls.into_values().collect(),
            },
            events: self.events,
            batches: self.batches,
        }
    }
}

fn parsed_tool_calls_to_provider(calls: &[ParsedToolCall]) -> Vec<ProviderToolCall> {
    calls
        .iter()
        .map(|call| ProviderToolCall {
            id: call.id.clone(),
            name: call.name.clone(),
            arguments: match &call.arguments {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                other => serde_json::to_string(other).unwrap_or_default(),
            },
        })
        .collect()
}

fn merge_usage(previous: Option<&TokenUsage>, reported: &TokenUsage) -> TokenUsage {
    TokenUsage {
        input_tokens: reported
            .input_tokens
            .or_else(|| previous.and_then(|u| u.input_tokens)),
        output_tokens: reported
            .output_tokens
            .or_else(|| previous.and_then(|u| u.output_tokens)),
        cache_read_tokens: reported
            .cache_read_tokens
            .or_else(|| previous.and_then(|u| u.cache_read_tokens)),
        cache_write_tokens: reported
            .cache_write_tokens
            .or_else(|| previous.and_then(|u| u.cache_write_tokens)),
    }
}

#[cfg(test)]
mod tool_call_accumulation_tests {
    use super::*;
    use crate::stream::StreamIdentity;
    use shenko_types::ids::EntityId;

    fn test_publisher() -> BoundedStreamPublisher {
        BoundedStreamPublisher::new(
            EntityId::new(),
            StreamIdentity {
                literal_content: false,
                direct_content: false,
                message_id: "msg-1".into(),
                part_id: "text".into(),
                stream_id: EntityId::new(),
                attempt_id: EntityId::new(),
            },
            None,
            None,
        )
    }

    #[test]
    fn stream_accumulator_collects_multi_chunk_tool_calls_across_responses_and_chat() -> Result<()>
    {
        // 1. OpenAI Responses SSE streaming: output_item.added + multi-chunk arguments.delta
        let responses_profile =
            crate::local_provider::LocalModelProvider::new("https://api.openai.com".into(), "gpt-5".into())
                .profile()
                .clone()
                .with_api_protocol(ApiProtocol::OpenAiResponses);
        let responses_compat = crate::compat::schema::resolve_provider_compat(&responses_profile);
        let publisher = test_publisher();
        let mut acc = StreamAccumulator::new(&responses_compat);
        let frames = [
            SseFrame {
                event: Some("response.output_item.added".into()),
                data: r#"{"output_index":0,"item":{"type":"function_call","call_id":"call_r1","name":"search_docs"}}"#.into(),
            },
            SseFrame {
                event: Some("response.function_call_arguments.delta".into()),
                data: r#"{"output_index":0,"delta":"{\"query\":"}"#.into(),
            },
            SseFrame {
                event: Some("response.function_call_arguments.delta".into()),
                data: r#"{"output_index":0,"delta":"\"keepalive\"}"}"#.into(),
            },
            SseFrame {
                event: Some("response.output_item.done".into()),
                data: r#"{"output_index":0,"item":{"type":"function_call","call_id":"call_r1","name":"search_docs"}}"#.into(),
            },
            SseFrame {
                event: Some("response.completed".into()),
                data: r#"{"response":{"status":"completed"}}"#.into(),
            },
        ];
        for (i, frame) in frames.iter().enumerate() {
            acc.push_frame(frame, &publisher, i as i64)?;
        }
        let outcome = acc.finish(Vec::new());
        assert_eq!(
            outcome.response.tool_calls,
            vec![ProviderToolCall {
                id: "call_r1".into(),
                name: "search_docs".into(),
                arguments: r#"{"query":"keepalive"}"#.into(),
            }]
        );

        // 2. OpenAI Chat Completions SSE streaming
        let chat_profile =
            crate::local_provider::LocalModelProvider::new("http://127.0.0.1:8000".into(), "qwen".into())
                .profile()
                .clone()
                .with_api_protocol(ApiProtocol::OpenAiCompletions);
        let chat_compat = crate::compat::schema::resolve_provider_compat(&chat_profile);
        let publisher2 = test_publisher();
        let mut chat_acc = StreamAccumulator::new(&chat_compat);
        let chat_frames = [
            SseFrame {
                event: None,
                data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_c1","function":{"name":"run","arguments":"{\"x\":"}}]}}]}"#.into(),
            },
            SseFrame {
                event: None,
                data: r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"42}"}}]},"finish_reason":"tool_calls"}]}"#.into(),
            },
        ];
        for (i, frame) in chat_frames.iter().enumerate() {
            chat_acc.push_frame(frame, &publisher2, i as i64)?;
        }
        let chat_outcome = chat_acc.finish(Vec::new());
        assert_eq!(
            chat_outcome.response.tool_calls,
            vec![ProviderToolCall {
                id: "call_c1".into(),
                name: "run".into(),
                arguments: r#"{"x":42}"#.into(),
            }]
        );

        // 3. Non-streaming OpenAI Responses populates InferenceResponse.tool_calls too
        let parsed = parse_openai_responses_response(
            r#"{"status":"completed","output":[{"type":"function_call","call_id":"call_ns","name":"ping","arguments":"{\"ok\":true}"}]}"#.into(),
            Vec::new(),
        )?;
        assert_eq!(
            parsed.response.tool_calls,
            vec![ProviderToolCall {
                id: "call_ns".into(),
                name: "ping".into(),
                arguments: r#"{"ok":true}"#.into(),
            }]
        );
        Ok(())
    }

    #[test]
    fn openai_compat_reasoning_extracts_thinking_field_and_leading_think_tag_safely() -> Result<()>
    {
        use crate::request::{TerminationEvidence, TerminationKind};
        use crate::stream::{InspectStreamSink, PublicStreamSink, PublicTextChunk, StreamSinkError};
        use std::sync::{Arc, Mutex};

        #[derive(Default)]
        struct CaptureSink {
            published_text: Mutex<String>,
            published_reasoning: Mutex<String>,
        }
        impl InspectStreamSink for CaptureSink {
            fn append_reasoning(
                &self,
                _request_id: EntityId,
                _identity: &StreamIdentity,
                _chunk_seq: u64,
                text: &str,
            ) -> std::result::Result<(), StreamSinkError> {
                self.published_reasoning
                    .lock()
                    .expect("reasoning lock")
                    .push_str(text);
                Ok(())
            }
            fn show_tool_calls(
                &self,
                _request_id: EntityId,
                _identity: &StreamIdentity,
                _events: Vec<StreamEvent>,
            ) {
            }
        }
        impl PublicStreamSink for CaptureSink {
            fn inspect_stream_sink(&self) -> Option<&dyn InspectStreamSink> {
                Some(self)
            }
            fn publish_text(
                &self,
                chunk: &PublicTextChunk,
            ) -> std::result::Result<(), StreamSinkError> {
                self.published_text
                    .lock()
                    .expect("text lock")
                    .push_str(&chunk.text);
                Ok(())
            }
            fn publish_terminal(
                &self,
                _request_id: EntityId,
                _terminal: &TerminationEvidence,
            ) -> std::result::Result<(), StreamSinkError> {
                Ok(())
            }
        }

        // 1. Non-streaming `thinking` field + untouched literal `<think>` in prose.
        let raw_thinking = r#"{"choices":[{"message":{"content":"说明 `<think>demo</think>` 用法。","thinking":"先确认示例语法"},"finish_reason":"stop"}]}"#;
        let parsed_thinking = parse_openai_completions_response(raw_thinking.into(), None, Vec::new())?;
        assert_eq!(parsed_thinking.response.reasoning.as_deref(), Some("先确认示例语法"));
        assert_eq!(parsed_thinking.response.content, "说明 `<think>demo</think>` 用法。");
        assert_eq!(parsed_thinking.response.raw_response, raw_thinking);

        // 2. Non-streaming null `reasoning_content` + leading `<think>...</think>` + `tool_calls`.
        let raw_tag = r#"{"choices":[{"message":{"content":"<think>先核对库存再回复</think>\n","reasoning_content":null,"tool_calls":[{"id":"call_1","type":"function","function":{"name":"lookup","arguments":"{\"id\":1}"}}]},"finish_reason":"tool_calls"}]}"#;
        let parsed_tag = parse_openai_completions_response(raw_tag.into(), None, Vec::new())?;
        assert_eq!(parsed_tag.response.reasoning.as_deref(), Some("先核对库存再回复"));
        assert_eq!(parsed_tag.response.content, "");
        assert_eq!(parsed_tag.response.tool_calls.len(), 1);
        assert_eq!(parsed_tag.response.raw_response, raw_tag);

        let chat_profile =
            crate::local_provider::LocalModelProvider::new("http://127.0.0.1:8000".into(), "qwen".into())
                .profile()
                .clone()
                .with_api_protocol(ApiProtocol::OpenAiCompletions);
        let chat_compat = crate::compat::schema::resolve_provider_compat(&chat_profile);

        let run_stream_case = |frames: &[&str]| -> Result<(StreamOutcome, String, String)> {
            let sink = Arc::new(CaptureSink::default());
            let publisher = BoundedStreamPublisher::new(
                EntityId::new(),
                StreamIdentity {
                    literal_content: true,
                    direct_content: false,
                    message_id: "msg-think".into(),
                    part_id: "text/0".into(),
                    stream_id: EntityId::new(),
                    attempt_id: EntityId::new(),
                },
                None,
                Some(sink.clone()),
            );
            let mut acc = StreamAccumulator::new(&chat_compat);
            for (i, data) in frames.iter().enumerate() {
                acc.push_frame(&SseFrame { event: None, data: (*data).into() }, &publisher, (i as i64) * 200)?;
            }
            acc.flush_pending(&publisher, 99_999)?;
            publisher.finish(
                &TerminationEvidence {
                    kind: TerminationKind::ProviderTerminal,
                    stop_reason: Some("stop".into()),
                    max_tokens: None,
                    output_tokens: None,
                    length: false,
                },
                100_000,
            )?;
            let outcome = acc.finish(Vec::new());
            let pub_text = sink.published_text.lock().expect("text").clone();
            let pub_reasoning = sink.published_reasoning.lock().expect("reasoning").clone();
            // Live published text & reasoning MUST match final outcome byte-for-byte.
            assert_eq!(pub_text, outcome.response.content);
            assert_eq!(pub_reasoning, outcome.response.reasoning.clone().unwrap_or_default());
            Ok((outcome, pub_text, pub_reasoning))
        };

        // 3. Native `thinking` + `reasoning_details` across frames before `tool_calls` + native wins over `<think>` in content.
        let (outcome_native, _, _) = run_stream_case(&[
            r#"{"choices":[{"delta":{"reasoning_content":"","thinking":"分片一"}}]}"#,
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"分片二"}]}}]}"#,
            r#"{"choices":[{"delta":{"content":"<think>字面正文</think>"}}]}"#,
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
        ])?;
        assert_eq!(outcome_native.response.reasoning.as_deref(), Some("分片一分片二"));
        assert_eq!(outcome_native.response.content, "<think>字面正文</think>");
        assert_eq!(
            shenko_types::subject::extract_reasoning_from_raw_response(&outcome_native.response.raw_response).as_deref(),
            Some("分片一分片二")
        );

        // 4. Cross-chunk `<thi` + `nk>` and `</th` + `ink>` and cross-chunk `\r`/`\n` after `</think>`:
        //    must NEVER leak thinking as published TextDelta before `</think>` closes.
        {
            let sink = Arc::new(CaptureSink::default());
            let publisher = BoundedStreamPublisher::new(
                EntityId::new(),
                StreamIdentity {
                    literal_content: true,
                    direct_content: false,
                    message_id: "msg-midstream".into(),
                    part_id: "text/0".into(),
                    stream_id: EntityId::new(),
                    attempt_id: EntityId::new(),
                },
                None,
                Some(sink.clone()),
            );
            let mut acc = StreamAccumulator::new(&chat_compat);
            let split_frames = [
                r#"{"choices":[{"delta":{"content":"\n  <thi"}}]}"#,
                r#"{"choices":[{"delta":{"content":"nk>流式思考"}}]}"#,
                r#"{"choices":[{"delta":{"content":"完成</th"}}]}"#,
                r#"{"choices":[{"delta":{"content":"ink>\r"}}]}"#,
                r#"{"choices":[{"delta":{"content":"\n\n可见"}}]}"#,
                r#"{"choices":[{"delta":{"content":"回复"},"finish_reason":"stop"}]}"#,
            ];
            for (i, data) in split_frames.iter().enumerate() {
                acc.push_frame(
                    &SseFrame { event: None, data: (*data).into() },
                    &publisher,
                    (i as i64) * 200,
                )?;
                if i < 3 {
                    // Before `</think>` completes, zero text may leak to subscribers.
                    publisher.flush((i as i64) * 200 + 150)?;
                    assert_eq!(
                        sink.published_text.lock().expect("text").as_str(),
                        "",
                        "thinking leaked to public text stream at frame {i}"
                    );
                }
            }
            acc.flush_pending(&publisher, 99_999)?;
            publisher.finish(
                &TerminationEvidence {
                    kind: TerminationKind::ProviderTerminal,
                    stop_reason: Some("stop".into()),
                    max_tokens: None,
                    output_tokens: None,
                    length: false,
                },
                100_000,
            )?;
            let outcome_split = acc.finish(Vec::new());
            let pub_text = sink.published_text.lock().expect("text").clone();
            let pub_reasoning = sink.published_reasoning.lock().expect("reasoning").clone();
            assert_eq!(pub_reasoning, "流式思考完成");
            assert_eq!(pub_text, "可见回复");
            assert_eq!(pub_text, outcome_split.response.content);
            assert_eq!(outcome_split.response.reasoning.as_deref(), Some("流式思考完成"));
            assert_eq!(
                shenko_types::subject::extract_reasoning_from_raw_response(&outcome_split.response.raw_response).as_deref(),
                Some("流式思考完成")
            );
        }

        // 5. Unclosed `<think>` flushes verbatim at EOF; reasoning stays None.
        let (outcome_unclosed, pub_unclosed, _) = run_stream_case(&[
            r#"{"choices":[{"delta":{"content":"<think>未闭合"}}]}"#,
            r#"{"choices":[{"delta":{"content":"内容"},"finish_reason":"stop"}]}"#,
        ])?;
        assert_eq!(outcome_unclosed.response.reasoning, None);
        assert_eq!(pub_unclosed, "<think>未闭合内容");

        // 6. Empty `<think></think>` flushes verbatim as visible text; reasoning stays None.
        let (outcome_empty_tag, pub_empty_tag, _) = run_stream_case(&[
            r#"{"choices":[{"delta":{"content":"<think>\n  "}}]}"#,
            r#"{"choices":[{"delta":{"content":"\n</think>\n正文"},"finish_reason":"stop"}]}"#,
        ])?;
        assert_eq!(outcome_empty_tag.response.reasoning, None);
        assert_eq!(pub_empty_tag, "<think>\n  \n</think>\n正文");

        // 7. 4-space indented Markdown code block and ordinary prose pass through immediately.
        let (outcome_indent, pub_indent, _) = run_stream_case(&[
            r#"{"choices":[{"delta":{"content":"  "}}]}"#,
            r#"{"choices":[{"delta":{"content":"  <think>code</think>"},"finish_reason":"stop"}]}"#,
        ])?;
        assert_eq!(outcome_indent.response.reasoning, None);
        assert_eq!(pub_indent, "    <think>code</think>");

        let (outcome_plain, pub_plain, _) = run_stream_case(&[
            r#"{"choices":[{"delta":{"content":"普通正文直通"}}]}"#,
            r#"{"choices":[{"delta":{"content":"无延迟"},"finish_reason":"stop"}]}"#,
        ])?;
        assert_eq!(outcome_plain.response.reasoning, None);
        assert_eq!(pub_plain, "普通正文直通无延迟");
        Ok(())
    }
}
