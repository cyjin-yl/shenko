//! Cross-provider message & transcript normalization.
//!
//! Modeled on `pi` (`@earendil-works/pi-ai/src/api/transform-messages.ts`) while
//! strictly preserving Shenko's §47.4 / §13.7 immutability invariants:
//!
//! * The sealed [`InferencePayload`] and session history are NEVER mutated in
//!   place. Every normalization produces a derived [`NormalizedTranscript`]
//!   projection for one specific wire binding.
//! * Images are NEVER silently downgraded when vision capability is unknown
//!   (`vision_supported: None`). Downgrading only occurs when the caller
//!   explicitly passes `vision_supported: Some(false)`.
//! * Anthropic 2026-10-21 message rules (assistant direct document, user
//!   citations) remain explicit validation errors rather than silent rewrites
//!   of the original speaker.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use shenko_types::object::Digest;

use crate::compat::schema::{ApiProtocol, ResolvedProviderCompat};
use crate::request::{InferenceMessage, InferencePart, InferencePayload};

const NON_VISION_USER_IMAGE_PLACEHOLDER: &str = "(image omitted: model does not support images)";
const NON_VISION_TOOL_IMAGE_PLACEHOLDER: &str =
    "(tool image omitted: model does not support images)";
const ERROR_TOOL_IMAGE_PLACEHOLDER: &str = "(image attached after the tool results)";
const ORPHANED_TOOL_RESULT_TEXT: &str = "No result provided";
const ASSISTANT_TOOL_BRIDGE_TEXT: &str = "I have processed the tool results.";

/// Identifies which provider/model produced an earlier assistant message so
/// opaque provider-specific replay signatures (`thinkingSignature`,
/// `reasoning_details`) are only replayed to the same origin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageOrigin {
    pub protocol: ApiProtocol,
    pub endpoint_origin: String,
    pub model_id: String,
}

/// One normalized content part in a cross-provider transcript projection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NormalizedPart {
    Text {
        text: String,
    },
    Image {
        media_type: String,
        bytes: Arc<[u8]>,
    },
    Video {
        media_type: String,
        frames: Vec<Arc<[u8]>>,
    },
    Document {
        source: String,
        #[serde(default)]
        media_type: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        citations_enabled: bool,
    },
    Citation {
        text: String,
        #[serde(default)]
        cited_text: String,
        #[serde(default)]
        document_index: Option<u32>,
        #[serde(default)]
        document_title: Option<String>,
    },
    SearchResult {
        source: String,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        content: String,
        #[serde(default)]
        citations_enabled: bool,
    },
    /// Native model thinking/reasoning block with optional verbatim provider
    /// replay metadata (`signature` for Anthropic / reasoning field name for
    /// OpenAI-compat, `reasoning_details` for OpenRouter/OpenAI structured
    /// reasoning replay).
    Thinking {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_details: Option<Vec<serde_json::Value>>,
    },
    /// Structured assistant tool invocation.
    ToolCall {
        id: String,
        name: String,
        arguments: serde_json::Value,
    },
    /// Structured tool execution result.
    ToolResult {
        tool_call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        content: Vec<NormalizedPart>,
        #[serde(default)]
        is_error: bool,
    },
}

impl NormalizedPart {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }

    pub fn image(media_type: impl Into<String>, bytes: Arc<[u8]>) -> Self {
        Self::Image {
            media_type: media_type.into(),
            bytes,
        }
    }

    pub fn is_visual(&self) -> bool {
        matches!(self, Self::Image { .. } | Self::Video { .. })
    }

    pub fn from_inference_part(part: &InferencePart) -> Self {
        match part {
            InferencePart::ToolCall { id, name, arguments } => Self::ToolCall {
                id: id.clone(), name: name.clone(), arguments: arguments.clone(),
            },
            InferencePart::ToolResult { tool_call_id, tool_name, content, is_error } => Self::ToolResult {
                tool_call_id: tool_call_id.clone(), tool_name: Some(tool_name.clone()),
                content: vec![Self::text(content)], is_error: *is_error,
            },
            InferencePart::Text { text } => Self::Text { text: text.clone() },
            InferencePart::Thinking { text } => Self::Thinking {
                text: text.clone(), signature: None, reasoning_details: None,
            },
            InferencePart::Image { media_type, bytes } => Self::Image {
                media_type: media_type.clone(),
                bytes: bytes.shared(),
            },
            InferencePart::Video { media_type, frames } => Self::Video {
                media_type: media_type.clone(), frames: frames.iter().map(|frame| frame.shared()).collect(),
            },
            InferencePart::Document {
                source,
                media_type,
                title,
                citations_enabled,
            } => Self::Document {
                source: source.clone(),
                media_type: media_type.clone(),
                title: title.clone(),
                citations_enabled: *citations_enabled,
            },
            InferencePart::Citation {
                text,
                cited_text,
                document_index,
                document_title,
            } => Self::Citation {
                text: text.clone(),
                cited_text: cited_text.clone(),
                document_index: *document_index,
                document_title: document_title.clone(),
            },
            InferencePart::SearchResult {
                source,
                title,
                content,
                citations_enabled,
            } => Self::SearchResult {
                source: source.clone(),
                title: title.clone(),
                content: content.clone(),
                citations_enabled: *citations_enabled,
            },
        }
    }
}

/// One normalized message in a derived wire projection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedMessage {
    pub role: String,
    pub parts: Vec<NormalizedPart>,
    /// Native reasoning text carried on an assistant message for replay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_content: Option<String>,
    /// Optional origin metadata for cross-model/cross-provider signature gating.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<MessageOrigin>,
}

impl NormalizedMessage {
    pub fn text(role: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            parts: vec![NormalizedPart::text(text)],
            reasoning_content: None,
            origin: None,
        }
    }

    pub fn from_inference_message(message: &InferenceMessage) -> Self {
        Self {
            role: message.role.clone(),
            parts: message
                .parts
                .iter()
                .map(NormalizedPart::from_inference_part)
                .collect(),
            reasoning_content: None,
            origin: None,
        }
    }

    pub fn is_tool_result(&self) -> bool {
        self.role == "tool"
            || self.role == "tool_result"
            || self
                .parts
                .iter()
                .any(|part| matches!(part, NormalizedPart::ToolResult { .. }))
    }

    pub fn is_system_like(&self) -> bool {
        self.role == "system" || self.role == "developer"
    }
}

/// A full derived transcript ready for wire projection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NormalizedTranscript {
    pub system_prompt: String,
    pub messages: Vec<NormalizedMessage>,
    pub max_tokens: Option<u64>,
    pub tools: Vec<serde_json::Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub native_options: BTreeMap<String, serde_json::Value>,
}

impl NormalizedTranscript {
    /// Lossless conversion from Shenko's sealed [`InferencePayload`].
    pub fn from_inference_payload(payload: &InferencePayload) -> Self {
        Self {
            system_prompt: payload.system_prompt.clone(),
            messages: payload
                .messages
                .iter()
                .map(NormalizedMessage::from_inference_message)
                .collect(),
            max_tokens: payload.max_tokens,
            tools: payload.tools.clone(),
            native_options: payload.native_options.clone(),
        }
    }

    /// True if any message in the transcript references tool calls or tool
    /// results (some OpenAI-compat proxies require `"tools": []` in this case).
    pub fn has_tool_history(&self) -> bool {
        self.messages.iter().any(|msg| {
            msg.is_tool_result()
                || msg.parts.iter().any(|part| {
                    matches!(
                        part,
                        NormalizedPart::ToolCall { .. } | NormalizedPart::ToolResult { .. }
                    )
                })
        })
    }
}

/// Options governing transcript normalization for a target provider binding.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranscriptTransformOptions {
    /// Target origin for same-model thinking signature checks. When `None`,
    /// existing thinking blocks on assistant messages without an explicit
    /// foreign `origin` are kept.
    pub target_origin: Option<MessageOrigin>,
    /// Explicit vision capability fact. `None` (unknown) NEVER drops images;
    /// only explicit `Some(false)` replaces images with text placeholders.
    pub vision_supported: Option<bool>,
    /// Whether reasoning/thinking is enabled on this request (activates
    /// `requires_reasoning_content_on_assistant_messages` empty-string replay).
    pub reasoning_enabled: bool,
    /// Whether to synthesize missing tool results for orphaned tool calls.
    pub synthesize_orphaned_tool_results: bool,
}

/// Result of splitting images out of an error tool result for APIs that reject
/// images inside `is_error: true` tool results (Anthropic Messages, mirrors
/// `pi-ai` `splitErrorToolResultImages` #10794).
#[derive(Debug, Clone, PartialEq)]
pub struct SplitErrorToolResult {
    pub text_parts: Vec<NormalizedPart>,
    pub caption: String,
    pub images: Vec<(String, Arc<[u8]>)>,
}

/// Split images out of an error tool result for Anthropic Messages.
/// Returns `None` when the tool result is not an error or contains no images.
pub fn split_error_tool_result_images(
    tool_call_id: &str,
    tool_name: Option<&str>,
    content: &[NormalizedPart],
    is_error: bool,
) -> Option<SplitErrorToolResult> {
    if !is_error {
        return None;
    }
    let images: Vec<(String, Arc<[u8]>)> = content
        .iter()
        .filter_map(|part| match part {
            NormalizedPart::Image { media_type, bytes } => {
                Some((media_type.clone(), Arc::clone(bytes)))
            }
            _ => None,
        })
        .collect();
    if images.is_empty() {
        return None;
    }
    let text_parts = replace_images_with_placeholder(content, ERROR_TOOL_IMAGE_PLACEHOLDER);
    let label = tool_name
        .filter(|name| !name.is_empty())
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();
    Some(SplitErrorToolResult {
        text_parts,
        caption: format!("Images from the error result of tool call {tool_call_id}{label}:"),
        images,
    })
}

fn replace_images_with_placeholder(
    parts: &[NormalizedPart],
    placeholder: &str,
) -> Vec<NormalizedPart> {
    let mut out = Vec::with_capacity(parts.len());
    let mut previous_was_placeholder = false;
    for part in parts {
        match part {
            NormalizedPart::Image { .. } => {
                if !previous_was_placeholder {
                    out.push(NormalizedPart::text(placeholder));
                }
                previous_was_placeholder = true;
            }
            NormalizedPart::Text { text } => {
                out.push(part.clone());
                previous_was_placeholder = text == placeholder;
            }
            other => {
                out.push(other.clone());
                previous_was_placeholder = false;
            }
        }
    }
    out
}

/// Normalize a tool call ID for cross-provider replay.
///
/// Mirrors `pi-ai/src/api/openai-completions.ts` and `transform-messages.ts`:
///
/// * OpenAI Responses generates pipe-separated `{call_id}|{item_id}` IDs that
///   can exceed 400 characters and contain `+`, `/`, `=`.
/// * OpenAI Chat Completions caps IDs at 40 characters.
/// * Anthropic Messages requires `^[a-zA-Z0-9_-]+$` up to 64 characters.
///
/// Truncation appends a deterministic 8-hex blake3 suffix of the original ID
/// so distinct tool calls sharing a prefix never collide.
pub fn normalize_tool_call_id(id: &str, protocol: ApiProtocol) -> String {
    let max_len = match protocol {
        ApiProtocol::OpenAiCompletions => 40,
        ApiProtocol::AnthropicMessages
        | ApiProtocol::OpenAiResponses
        | ApiProtocol::GoogleGenerativeAi => 64,
    };

    let sanitize = |segment: &str| -> String {
        segment
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                    ch
                } else {
                    '_'
                }
            })
            .collect()
    };

    let candidate = if let Some((call_id, item_id)) = id.split_once('|') {
        let c = sanitize(call_id);
        let item = sanitize(item_id);
        if item.is_empty() {
            c
        } else {
            format!("{c}_{item}")
        }
    } else if matches!(protocol, ApiProtocol::AnthropicMessages) {
        sanitize(id)
    } else {
        id.to_string()
    };

    if candidate.len() <= max_len {
        return candidate;
    }

    let hash = Digest::blake3(id.as_bytes()).0;
    let suffix = &hash[..8];
    let prefix_len = max_len.saturating_sub(suffix.len() + 1).max(1);
    let prefix: String = candidate.chars().take(prefix_len).collect();
    format!("{prefix}_{suffix}")
}

/// Normalize a [`NormalizedTranscript`] for a resolved provider compatibility
/// profile.
pub fn transform_transcript(
    transcript: &NormalizedTranscript,
    compat: &ResolvedProviderCompat,
    options: &TranscriptTransformOptions,
) -> NormalizedTranscript {
    let protocol = compat.protocol();
    let supports_mid_convo_system = compat.supports_mid_convo_system_messages();
    let (requires_assistant_after_tool, requires_thinking_as_text, requires_reasoning_content) =
        match compat {
            ResolvedProviderCompat::OpenAiCompletions(c) => (
                c.requires_assistant_after_tool_result.value,
                c.requires_thinking_as_text.value,
                c.requires_reasoning_content_on_assistant_messages.value,
            ),
            _ => (false, false, false),
        };

    let mut system_prompt = transcript.system_prompt.clone();
    let mut tool_call_id_map: HashMap<String, String> = HashMap::new();

    // Pass 1: fold unsupported mid-conversation system messages, downgrade
    // images only when explicitly non-vision, normalize tool call IDs, and
    // sanitize thinking blocks across provider boundaries.
    let mut first_pass: Vec<NormalizedMessage> = Vec::with_capacity(transcript.messages.len());
    for msg in &transcript.messages {
        if msg.is_system_like() && !supports_mid_convo_system {
            let text = collect_plain_text(&msg.parts);
            if !text.is_empty() {
                if !system_prompt.is_empty() {
                    system_prompt.push_str("\n\n");
                }
                system_prompt.push_str(&text);
            }
            continue;
        }

        let mut parts = if options.vision_supported == Some(false) {
            let placeholder = if msg.is_tool_result() {
                NON_VISION_TOOL_IMAGE_PLACEHOLDER
            } else {
                NON_VISION_USER_IMAGE_PLACEHOLDER
            };
            downgrade_parts_images(&msg.parts, placeholder)
        } else {
            msg.parts.clone()
        };

        let mut reasoning_content = msg.reasoning_content.clone();

        if msg.role == "assistant" {
            let is_same_origin = match (&options.target_origin, &msg.origin) {
                (Some(target), Some(source)) => target == source,
                _ => true,
            };
            let mut next_parts = Vec::with_capacity(parts.len());
            for part in parts {
                match part {
                    NormalizedPart::Thinking {
                        text,
                        signature,
                        reasoning_details,
                    } => {
                        if !is_same_origin {
                            // Never replay foreign opaque signatures or
                            // encrypted reasoning blobs to another provider.
                            if !text.trim().is_empty() {
                                if requires_thinking_as_text {
                                    next_parts.push(NormalizedPart::text(text));
                                } else {
                                    next_parts.push(NormalizedPart::Thinking {
                                        text,
                                        signature: None,
                                        reasoning_details: None,
                                    });
                                }
                            }
                        } else if requires_thinking_as_text {
                            if !text.trim().is_empty() {
                                next_parts.push(NormalizedPart::text(text));
                            }
                        } else {
                            next_parts.push(NormalizedPart::Thinking {
                                text,
                                signature,
                                reasoning_details,
                            });
                        }
                    }
                    NormalizedPart::ToolCall {
                        id,
                        name,
                        arguments,
                    } => {
                        let normalized = if is_same_origin { id.clone() } else { normalize_tool_call_id(&id, protocol) };
                        if normalized != id {
                            tool_call_id_map.insert(id, normalized.clone());
                        }
                        next_parts.push(NormalizedPart::ToolCall {
                            id: normalized,
                            name,
                            arguments,
                        });
                    }
                    other => next_parts.push(other),
                }
            }
            parts = next_parts;

            // DeepSeek and compatible reasoning endpoints require every
            // replayed assistant turn to carry `reasoning_content` when
            // reasoning is active.
            if requires_reasoning_content
                && options.reasoning_enabled
                && reasoning_content.is_none()
            {
                let thinking_text = parts
                    .iter()
                    .filter_map(|part| match part {
                        NormalizedPart::Thinking { text, .. } if !text.is_empty() => {
                            Some(text.as_str())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                reasoning_content = Some(thinking_text);
            }
        } else if msg.is_tool_result() {
            for part in &mut parts {
                if let NormalizedPart::ToolResult { tool_call_id, .. } = part
                    && let Some(mapped) = tool_call_id_map.get(tool_call_id)
                {
                    *tool_call_id = mapped.clone();
                }
            }
        }

        first_pass.push(NormalizedMessage {
            role: msg.role.clone(),
            parts,
            reasoning_content,
            origin: msg.origin.clone(),
        });
    }

    // Pass 2: optionally synthesize missing tool results for orphaned tool
    // calls, and bridge tool-result -> user transitions when required.
    let mut result: Vec<NormalizedMessage> = Vec::with_capacity(first_pass.len());
    let mut pending_tool_calls: Vec<(String, String)> = Vec::new();
    let mut seen_tool_results: HashSet<String> = HashSet::new();
    let mut last_was_tool_result = false;

    let flush_orphaned_calls = |pending: &mut Vec<(String, String)>,
                                seen: &mut HashSet<String>,
                                out: &mut Vec<NormalizedMessage>,
                                last_tool: &mut bool| {
        if pending.is_empty() {
            return;
        }
        for (call_id, call_name) in pending.drain(..) {
            if !seen.contains(&call_id) {
                out.push(NormalizedMessage {
                    role: "tool".into(),
                    parts: vec![NormalizedPart::ToolResult {
                        tool_call_id: call_id,
                        tool_name: Some(call_name),
                        content: vec![NormalizedPart::text(ORPHANED_TOOL_RESULT_TEXT)],
                        is_error: true,
                    }],
                    reasoning_content: None,
                    origin: None,
                });
                *last_tool = true;
            }
        }
        seen.clear();
    };

    for msg in first_pass {
        if msg.role == "assistant" {
            if options.synthesize_orphaned_tool_results {
                flush_orphaned_calls(
                    &mut pending_tool_calls,
                    &mut seen_tool_results,
                    &mut result,
                    &mut last_was_tool_result,
                );
            }
            for part in &msg.parts {
                if let NormalizedPart::ToolCall { id, name, .. } = part {
                    pending_tool_calls.push((id.clone(), name.clone()));
                }
            }
            last_was_tool_result = false;
            result.push(msg);
        } else if msg.is_tool_result() {
            for part in &msg.parts {
                if let NormalizedPart::ToolResult { tool_call_id, .. } = part {
                    seen_tool_results.insert(tool_call_id.clone());
                }
            }
            last_was_tool_result = true;
            result.push(msg);
        } else if msg.role == "user" {
            if options.synthesize_orphaned_tool_results {
                flush_orphaned_calls(
                    &mut pending_tool_calls,
                    &mut seen_tool_results,
                    &mut result,
                    &mut last_was_tool_result,
                );
            }
            if requires_assistant_after_tool && last_was_tool_result {
                let mut bridge = NormalizedMessage::text("assistant", ASSISTANT_TOOL_BRIDGE_TEXT);
                if requires_reasoning_content && options.reasoning_enabled {
                    bridge.reasoning_content = Some(String::new());
                }
                result.push(bridge);
            }
            last_was_tool_result = false;
            result.push(msg);
        } else {
            last_was_tool_result = false;
            result.push(msg);
        }
    }

    if options.synthesize_orphaned_tool_results {
        flush_orphaned_calls(
            &mut pending_tool_calls,
            &mut seen_tool_results,
            &mut result,
            &mut last_was_tool_result,
        );
    }

    NormalizedTranscript {
        system_prompt,
        messages: result,
        max_tokens: transcript.max_tokens,
        tools: transcript.tools.clone(),
        native_options: transcript.native_options.clone(),
    }
}

fn downgrade_parts_images(parts: &[NormalizedPart], placeholder: &str) -> Vec<NormalizedPart> {
    let mut out = Vec::with_capacity(parts.len());
    let mut prev_placeholder = false;
    for part in parts {
        match part {
            NormalizedPart::Image { .. } | NormalizedPart::Video { .. } => {
                if !prev_placeholder {
                    out.push(NormalizedPart::text(placeholder));
                }
                prev_placeholder = true;
            }
            NormalizedPart::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
            } => {
                out.push(NormalizedPart::ToolResult {
                    tool_call_id: tool_call_id.clone(),
                    tool_name: tool_name.clone(),
                    content: replace_images_with_placeholder(
                        content,
                        NON_VISION_TOOL_IMAGE_PLACEHOLDER,
                    ),
                    is_error: *is_error,
                });
                prev_placeholder = false;
            }
            NormalizedPart::Text { text } => {
                out.push(part.clone());
                prev_placeholder = text == placeholder;
            }
            other => {
                out.push(other.clone());
                prev_placeholder = false;
            }
        }
    }
    out
}

fn collect_plain_text(parts: &[NormalizedPart]) -> String {
    let mut out = String::new();
    for part in parts {
        match part {
            NormalizedPart::Text { text } | NormalizedPart::Citation { text, .. } => {
                out.push_str(text);
            }
            NormalizedPart::Document {
                source,
                media_type,
                title,
                ..
            } => {
                out.push_str(&crate::compat::wire::document_text(
                    source,
                    media_type.as_deref(),
                    title.as_deref(),
                ));
            }
            NormalizedPart::SearchResult {
                source,
                title,
                content,
                ..
            } => {
                out.push_str(&format!(
                    "[{source}] {}\n{content}",
                    title.as_deref().unwrap_or_default()
                ));
            }
            _ => {}
        }
    }
    out
}
