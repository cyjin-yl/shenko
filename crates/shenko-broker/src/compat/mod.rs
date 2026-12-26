//! Unified `pi-ai`-inspired provider compatibility & protocol normalization layer.
//!
//! Smooths cross-provider wire differences (OpenAI Completions, OpenAI
//! Responses, Anthropic Messages, Google Generative AI, and local engines such
//! as vLLM, SGLang, llama.cpp, NInfer, Strata, and 1Cat-vLLM) while strictly
//! preserving Shenko's core invariants:
//!
//! * **§13.6 / §13.7 Capability honesty:** every resolved compat setting tracks
//!   its [`CompatProvenance`] (`Declared` vs `Probed` vs `HeuristicDefault`).
//!   Unprobed heuristics never advertise probed/confirmed backend capabilities
//!   and never fabricate KV residency, prefix-cache, or effort support.
//! * **§13.7 Verbatim passthrough:** `native_options`, `raw_response`,
//!   `reasoning`, `reasoning_details`, provider handles, `citations`,
//!   `ratelimit_headers`, and raw HTTP rejection bodies pass through intact.
//! * **#409 Reasoning-only answer invariant:** both blocking and streaming
//!   paths across every OpenAI-compatible, native, and Anthropic provider
//!   preserve verbatim native reasoning text alongside visible content.

pub mod messages;
pub mod response;
pub mod schema;
pub mod wire;

pub use messages::{
    MessageOrigin, NormalizedMessage, NormalizedPart, NormalizedTranscript, SplitErrorToolResult,
    TranscriptTransformOptions, normalize_tool_call_id, split_error_tool_result_images,
    transform_transcript,
};
pub use response::{
    NormalizedStopReason, ParsedResponse, ParsedToolCall, StreamAccumulator,
    extract_openai_reasoning, parse_anthropic_messages_frame, parse_google_generative_ai_frame,
    parse_openai_completions_frame, parse_openai_responses_frame, parse_response,
    parse_stream_frame,
};
pub use schema::{
    AnthropicMessagesCompat, ApiProtocol, ChatTemplateKwargValue, ChatTemplateVar,
    CompatProvenance, CompatSetting, DEFAULT_THINKING_BUDGETS, GoogleGenerativeAiCompat,
    MIN_ANSWER_TOKENS, MaxTokensField, OpenAiCompletionsCompat, OpenAiResponsesCompat,
    ProviderCompat, ResolvedAnthropicMessagesCompat, ResolvedGoogleGenerativeAiCompat,
    ResolvedOpenAiCompletionsCompat, ResolvedOpenAiResponsesCompat, ResolvedProviderCompat,
    SessionAffinityFormat, ThinkingBudgets, ThinkingFormat, ThinkingLevel,
    ThinkingTokenBudgetField, detect_anthropic_messages_compat, detect_google_generative_ai_compat,
    detect_openai_completions_compat, detect_openai_responses_compat, resolve_provider_compat,
};
pub use wire::{
    ProjectedRequest, ReasoningRequestOptions, adjust_max_tokens_for_thinking,
    clamp_thinking_budget_to_answer_room, project_request, project_request_with_options,
    project_transcript,
};

use anyhow::Result;
use std::time::Duration;
use tokio::time::Instant;

use crate::anthropic_rules::ANTHROPIC_API_VERSION;
use crate::capability::BackendCapabilitySnapshot;
use crate::effort::{AnthropicEffort, OpenAiEffort, ProviderEffort};
use crate::profile::{AuthMethod, ProviderProfile};
use crate::request::{InferencePayload, ProviderRejection};
use crate::stream::{BoundedStreamPublisher, SseDecoder, StreamOutcome};

/// Upper bound on verbatim HTTP error body retained on rejection/failure.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;

/// A non-rejection HTTP failure (e.g. 5xx, 3xx, 408, 409) whose terminal
/// remote outcome remains [`crate::request::TerminationKind::Unknown`],
/// carrying the verbatim response body for diagnostics without leaking it into
/// the runtime error journal.
#[derive(Debug, thiserror::Error)]
#[error("{provider} HTTP {http_status}; terminal outcome unknown")]
pub struct ProviderHttpError {
    pub provider: &'static str,
    pub http_status: u16,
    pub raw_body: Option<String>,
}

/// High-level facade binding one [`ProviderProfile`] to its resolved
/// [`ResolvedProviderCompat`] for request projection, response parsing, and
/// streaming accumulation.
#[derive(Debug, Clone)]
pub struct ProviderAdapter<'a> {
    profile: &'a ProviderProfile,
    compat: ResolvedProviderCompat,
}

impl<'a> ProviderAdapter<'a> {
    pub fn for_profile(profile: &'a ProviderProfile) -> Self {
        let compat = resolve_provider_compat(profile);
        Self { profile, compat }
    }

    /// Refine heuristic defaults with real backend probe evidence.
    pub fn with_probe(mut self, snapshot: &BackendCapabilitySnapshot) -> Self {
        self.compat = self.compat.apply_probe(snapshot);
        self
    }

    pub fn protocol(&self) -> ApiProtocol {
        self.compat.protocol()
    }

    pub fn compat(&self) -> &ResolvedProviderCompat {
        &self.compat
    }

    /// Full HTTP endpoint URL for one blocking or streamed call.
    pub fn endpoint_url(&self, base_url: &str, model: &str, stream: bool) -> String {
        format!(
            "{}{}",
            base_url.trim_end_matches('/'),
            self.protocol().endpoint_path(model, stream)
        )
    }

    pub fn project_request(
        &self,
        payload: &InferencePayload,
        model: &str,
        stream: bool,
    ) -> Result<ProjectedRequest> {
        project_request_with_options(
            self.profile,
            &self.compat,
            payload,
            model,
            stream,
            &ReasoningRequestOptions::default(),
        )
    }

    pub fn project_request_with_options(
        &self,
        payload: &InferencePayload,
        model: &str,
        stream: bool,
        options: &ReasoningRequestOptions,
    ) -> Result<ProjectedRequest> {
        project_request_with_options(
            self.profile,
            &self.compat,
            payload,
            model,
            stream,
            options,
        )
    }

    pub fn parse_response(
        &self,
        raw_response: String,
        ratelimit_headers: Vec<(String, String)>,
    ) -> Result<ParsedResponse> {
        parse_response(
            self.protocol(),
            raw_response,
            Some(self.profile),
            ratelimit_headers,
        )
    }

    pub fn stream_accumulator(&self) -> StreamAccumulator {
        StreamAccumulator::for_profile(self.profile, &self.compat)
    }

    pub(crate) async fn execute_complete(
        &self,
        transport: &HttpTransport<'_>,
        payload: &InferencePayload,
        model: &str,
    ) -> Result<ParsedResponse> {
        let projected = self.project_request(payload, model, false)?;
        let resp = apply_extra_headers(
            apply_profile_auth(
                transport
                    .client
                    .post(self.endpoint_url(transport.base_url, model, false)),
                self.profile,
                transport.api_key,
            ),
            &projected.extra_headers,
        )
        .header("content-type", "application/json")
        .json(&projected.body)
        .send()
        .await?;
        let (resp, ratelimit_headers) =
            check_http_response(resp, transport.provider_label).await?;
        let raw_response = resp.text().await?;
        let mut parsed = self.parse_response(raw_response, ratelimit_headers)?;
        normalize_tool_call_booleans(
            &payload.tools,
            &mut parsed.response.tool_calls,
            Some(&mut parsed.tool_calls),
        );
        Ok(parsed)
    }

    pub(crate) async fn execute_stream(
        &self,
        transport: &HttpTransport<'_>,
        payload: &InferencePayload,
        model: &str,
        publisher: &BoundedStreamPublisher,
        idle_window: Option<Duration>,
    ) -> Result<StreamOutcome> {
        let projected = self.project_request(payload, model, true)?;
        let request = apply_extra_headers(
            apply_profile_auth(
                transport
                    .client
                    .post(self.endpoint_url(transport.base_url, model, true)),
                self.profile,
                transport.api_key,
            ),
            &projected.extra_headers,
        )
        .header("content-type", "application/json")
        .json(&projected.body);
        let mut progress = StreamProgressDeadline::new(idle_window);
        let (resp, ratelimit_headers) = progress.wait(async {
            check_http_response(request.send().await?, transport.provider_label).await
        }).await??;
        let mut outcome =
            drive_sse_stream(resp, self, publisher, ratelimit_headers, &mut progress).await?;
        normalize_tool_call_booleans(&payload.tools, &mut outcome.response.tool_calls, None);
        Ok(outcome)
    }
}

/// Shared non-redirecting HTTP transport parameters for one provider call.
pub(crate) struct HttpTransport<'a> {
    pub client: &'a reqwest::Client,
    pub base_url: &'a str,
    pub api_key: Option<&'a str>,
    pub provider_label: &'static str,
}

/// TCP keep-alive probe interval for provider HTTP connections so idle
/// intermediate proxies or dead peers are detected promptly.
pub const HTTP_TCP_KEEPALIVE_SECS: u64 = 30;
/// Bounded TCP/TLS connect timeout for provider HTTP connections.
pub const HTTP_CONNECT_TIMEOUT_SECS: u64 = 30;

fn http_connect_timeout(window: Duration) -> Duration {
    window.min(Duration::from_secs(HTTP_CONNECT_TIMEOUT_SECS))
}

/// Build one redirect-disabled HTTP client bound to a sealed provider endpoint.
/// Automatic 3xx redirects would replay frozen prompts/credentials on another
/// host while attributing the receipt here, so redirects remain terminal unknown.
pub(crate) fn build_http_client(
    timeout_ms: u64,
    allow_invalid_certs: bool,
) -> Result<reqwest::Client> {
    let timeout = Duration::from_millis(timeout_ms);
    Ok(http_client_builder(timeout, allow_invalid_certs).timeout(timeout).build()?)
}

pub(crate) fn http_client_builder(window: Duration, allow_invalid_certs: bool) -> reqwest::ClientBuilder {
    let mut builder = reqwest::Client::builder()
        .connect_timeout(http_connect_timeout(window))
        .tcp_keepalive(Some(Duration::from_secs(HTTP_TCP_KEEPALIVE_SECS)));
    if allow_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }
    builder.redirect(reqwest::redirect::Policy::none())
}

/// Resolve an explicit effort name ONLY from a declared (or pinned version)
/// wire contract. Unprobed heuristic defaults NEVER authorize effort mapping
/// (§13.6 / §13.7 honesty invariant).
pub fn resolve_declared_effort(
    profile: &ProviderProfile,
    requested: &str,
) -> Option<ProviderEffort> {
    match ApiProtocol::from_profile(profile) {
        ApiProtocol::AnthropicMessages => {
            let api_version = profile
                .api_version
                .as_deref()
                .unwrap_or(ANTHROPIC_API_VERSION);
            if api_version != ANTHROPIC_API_VERSION {
                return None;
            }
            AnthropicEffort::from_name(requested)
                .map(|level| ProviderEffort::AnthropicMessages { level })
        }
        ApiProtocol::OpenAiCompletions => {
            let Some(ProviderCompat::OpenAiCompletions(declared)) = profile.compat.as_deref() else {
                // Heuristic defaults never fabricate effort support.
                return None;
            };
            if declared.supports_reasoning_effort == Some(false) {
                return None;
            }
            let format = match (declared.thinking_format, declared.supports_reasoning_effort) {
                (Some(format), _) => format,
                (None, Some(true)) => ThinkingFormat::OpenAi,
                (None, _) => return None,
            };
            match format {
                // Formats whose `ProviderEffort` projection emits `reasoning_effort`
                // require explicit `supports_reasoning_effort = Some(true)`.
                ThinkingFormat::OpenAi
                | ThinkingFormat::DeepSeek
                | ThinkingFormat::Zai
                | ThinkingFormat::Together
                | ThinkingFormat::Qwen => {
                    if declared.supports_reasoning_effort != Some(true) {
                        return None;
                    }
                }
                // Formats that carry effort natively without `reasoning_effort`
                // (`reasoning.effort` or string `thinking`).
                ThinkingFormat::OpenRouter
                | ThinkingFormat::AntLing
                | ThinkingFormat::StringThinking => {}
                // Boolean-only or dynamic template-kwarg formats cannot distinguish
                // named effort levels through the Copy `ProviderEffort` contract.
                ThinkingFormat::QwenChatTemplate
                | ThinkingFormat::ChatTemplate
                | ThinkingFormat::Baseten => return None,
            }
            let level = OpenAiEffort::from_name(requested)?;
            Some(ProviderEffort::OpenAiCompletions { format, level })
        }
        ApiProtocol::OpenAiResponses | ApiProtocol::GoogleGenerativeAi => None,
    }
}

/// Extract ONLY the allowlisted quota rate-limit headers verbatim.
pub(crate) fn extract_ratelimit_headers(response: &reqwest::Response) -> Vec<(String, String)> {
    response
        .headers()
        .iter()
        .filter(|(name, _)| name.as_str().starts_with(crate::QUOTA_HEADER_PREFIX))
        .map(|(name, value)| {
            (
                name.as_str().to_string(),
                value.to_str().unwrap_or_default().to_string(),
            )
        })
        .collect()
}

/// Apply the profile's bound credential header and optional Anthropic API
/// version header to an outgoing HTTP request.
pub(crate) fn apply_profile_auth(
    mut builder: reqwest::RequestBuilder,
    profile: &ProviderProfile,
    api_key: Option<&str>,
) -> reqwest::RequestBuilder {
    if ApiProtocol::from_profile(profile) == ApiProtocol::AnthropicMessages {
        let version = profile
            .api_version
            .as_deref()
            .unwrap_or(ANTHROPIC_API_VERSION);
        builder = builder.header("anthropic-version", version);
    }
    let Some(key) = api_key else {
        return builder;
    };
    match profile.effective_auth() {
        AuthMethod::Bearer => builder.header("authorization", format!("Bearer {key}")),
        AuthMethod::ApiKeyHeader => {
            let header = if profile.auth.header.is_empty() {
                "x-api-key"
            } else {
                profile.auth.header.as_str()
            };
            builder.header(header, key)
        }
        AuthMethod::None => builder,
    }
}

/// Apply any extra non-secret headers emitted by request projection (e.g.
/// session affinity headers).
pub(crate) fn apply_extra_headers(
    mut builder: reqwest::RequestBuilder,
    headers: &[(String, String)],
) -> reqwest::RequestBuilder {
    for (name, value) in headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    builder
}

/// Check HTTP status, extract allowlisted quota headers, and retain bounded
/// verbatim error bodies on failure/rejection.
pub(crate) async fn check_http_response(
    response: reqwest::Response,
    provider_label: &'static str,
) -> Result<(reqwest::Response, Vec<(String, String)>)> {
    let ratelimit_headers = extract_ratelimit_headers(&response);
    if response.status().is_success() {
        return Ok((response, ratelimit_headers));
    }
    let status = response.status();
    let raw_body = read_bounded_error_body(response).await;
    if let Some(rejection) =
        ProviderRejection::from_status_with_body(status, ratelimit_headers, raw_body.clone())
    {
        return Err(rejection.into());
    }
    Err(ProviderHttpError {
        provider: provider_label,
        http_status: status.as_u16(),
        raw_body,
    }
    .into())
}

async fn read_bounded_error_body(mut response: reqwest::Response) -> Option<String> {
    let mut bytes = Vec::new();
    while let Ok(Some(chunk)) = response.chunk().await {
        let remaining = MAX_ERROR_BODY_BYTES.saturating_sub(bytes.len());
        if remaining == 0 {
            break;
        }
        let take = chunk.len().min(remaining);
        bytes.extend_from_slice(&chunk[..take]);
        if bytes.len() >= MAX_ERROR_BODY_BYTES {
            break;
        }
    }
    if bytes.is_empty() {
        None
    } else {
        Some(String::from_utf8_lossy(&bytes).into_owned())
    }
}

/// The same absolute deadline covers headers, prefill and all bytes up to the
/// first decoded model output. Framing and keepalives never move that deadline.
pub(crate) struct StreamProgressDeadline(Option<(Duration, Instant)>);

#[derive(Debug, thiserror::Error)]
#[error("no new model output for {} ms", .0.as_millis())]
pub(crate) struct StreamIdleTimeout(Duration);

impl StreamProgressDeadline {
    pub(crate) fn new(window: Option<Duration>) -> Self {
        Self(window.map(|window| (window, Instant::now() + window)))
    }

    pub(crate) fn renew(&mut self) {
        if let Some((window, deadline)) = &mut self.0 {
            *deadline = Instant::now() + *window;
        }
    }

    pub(crate) async fn wait<F: Future>(&self, operation: F) -> Result<F::Output, StreamIdleTimeout> {
        if let Some((window, deadline)) = self.0 {
            tokio::select! {
                biased;
                _ = tokio::time::sleep_until(deadline) => Err(StreamIdleTimeout(window)),
                _result = operation => Ok(_result),
            }
        } else {
            Ok(operation.await)
        }
    }
}

/// Read an HTTP SSE body chunk-by-chunk, feed frames through [`SseDecoder`]
/// and [`StreamAccumulator`], publish events to [`BoundedStreamPublisher`],
/// and produce the final [`StreamOutcome`].
async fn drive_sse_stream(
    mut response: reqwest::Response,
    adapter: &ProviderAdapter<'_>,
    publisher: &BoundedStreamPublisher,
    ratelimit_headers: Vec<(String, String)>,
    progress: &mut StreamProgressDeadline,
) -> Result<StreamOutcome> {
    let mut decoder = SseDecoder::new();
    let mut accumulator = adapter.stream_accumulator();
    let mut buffer: Vec<u8> = Vec::new();

    while let Some(chunk) = progress.wait(response.chunk()).await?? {
        buffer.extend_from_slice(&chunk);
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=position).collect();
            let line = String::from_utf8_lossy(&line);
            let Some(frame) = decoder.feed_line(&line) else {
                continue;
            };
            if accumulator.push_frame(&frame, publisher, now_ms())? {
                progress.renew();
            }
        }
    }

    // Flush any final line/frame that arrived without a trailing blank line
    // before the server closed the HTTP stream cleanly.
    if !buffer.is_empty() {
        let tail = String::from_utf8_lossy(&buffer);
        if let Some(frame) = decoder.feed_line(&tail) {
            accumulator.push_frame(&frame, publisher, now_ms())?;
        }
    }
    if let Some(frame) = decoder.finish() {
        accumulator.push_frame(&frame, publisher, now_ms())?;
    }

    Ok(accumulator.finish(ratelimit_headers))
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn schema_is_boolean(prop: &serde_json::Value) -> bool {
    match prop.get("type") {
        Some(serde_json::Value::String(t)) => t == "boolean",
        Some(serde_json::Value::Array(ts)) => {
            let mut has_bool = false;
            for item in ts {
                match item.as_str() {
                    Some("boolean") => has_bool = true,
                    Some("string") => return false,
                    _ => {}
                }
            }
            has_bool
        }
        _ => prop
            .get("anyOf")
            .or_else(|| prop.get("oneOf"))
            .and_then(serde_json::Value::as_array)
            .is_some_and(|branches| {
                let mut has_bool = false;
                for branch in branches {
                    if branch.get("type").and_then(serde_json::Value::as_str) == Some("string") {
                        return false;
                    }
                    if schema_is_boolean(branch) {
                        has_bool = true;
                    }
                }
                has_bool
            }),
    }
}

/// Normalize Python/XML stringified booleans (`"True"`, `"False"`, `"true"`,
/// `"false"`) on top-level tool arguments whose declared JSON Schema property
/// type is strictly boolean. Never modifies string-typed properties, invalid
/// JSON, or the verbatim `raw_response`.
fn normalize_tool_call_booleans(
    offered_tools: &[serde_json::Value],
    provider_calls: &mut [crate::request::ProviderToolCall],
    mut parsed_calls: Option<&mut Vec<ParsedToolCall>>,
) {
    if provider_calls.is_empty() || offered_tools.is_empty() {
        return;
    }
    let mut bool_props: std::collections::HashMap<&str, Vec<&str>> =
        std::collections::HashMap::new();
    for tool in offered_tools {
        let Some(func) = tool.get("function") else { continue };
        let Some(name) = func.get("name").and_then(serde_json::Value::as_str) else { continue };
        let Some(props) = func
            .pointer("/parameters/properties")
            .and_then(serde_json::Value::as_object)
        else {
            continue;
        };
        let keys: Vec<&str> = props
            .iter()
            .filter_map(|(k, v)| schema_is_boolean(v).then_some(k.as_str()))
            .collect();
        if !keys.is_empty() {
            bool_props.insert(name, keys);
        }
    }
    if bool_props.is_empty() {
        return;
    }
    for (idx, call) in provider_calls.iter_mut().enumerate() {
        let Some(keys) = bool_props.get(call.name.as_str()) else { continue };
        let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&call.arguments) else {
            continue;
        };
        let Some(obj) = value.as_object_mut() else { continue };
        let mut changed = false;
        for key in keys {
            if let Some(slot) = obj.get_mut(*key)
                && let Some(raw) = slot.as_str()
            {
                let coerced = match raw {
                    "true" | "True" | "TRUE" => Some(true),
                    "false" | "False" | "FALSE" => Some(false),
                    _ => None,
                };
                if let Some(b) = coerced {
                    *slot = serde_json::Value::Bool(b);
                    changed = true;
                }
            }
        }
        if changed && let Ok(serialized) = serde_json::to_string(&value) {
            call.arguments = serialized;
            if let Some(parsed) = parsed_calls.as_deref_mut()
                && let Some(parsed_call) = parsed.get_mut(idx)
            {
                parsed_call.arguments = value;
            }
        }
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn http_client_builder_applies_keepalive_and_bounded_connect_timeout() -> Result<()> {
        assert_eq!(http_connect_timeout(Duration::from_secs(600)), Duration::from_secs(30));
        assert_eq!(http_connect_timeout(Duration::from_secs(5)), Duration::from_secs(5));

        // Real reqwest::Client builds cleanly with keep-alive + connect timeout + no redirects.
        let _client = build_http_client(120_000, false)?;
        let _insecure = build_http_client(15_000, true)?;
        Ok(())
    }

    #[test]
    fn wire_boolean_normalization_coerces_only_declared_boolean_fields() {
        let tools = vec![serde_json::json!({
            "type": "function",
            "function": {
                "name": "semantic_wait",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string"},
                        "condition": {"type": ["string", "null"]},
                        "quiet": {"type": ["boolean", "null"]}
                    }
                }
            }
        })];
        let mut provider_calls = vec![crate::request::ProviderToolCall {
            id: "call_1".into(),
            name: "semantic_wait".into(),
            arguments: r#"{"action":"start","condition":"True","quiet":"True"}"#.into(),
        }];
        let mut parsed_calls = vec![ParsedToolCall {
            id: "call_1".into(),
            name: "semantic_wait".into(),
            arguments: serde_json::json!({"action":"start","condition":"True","quiet":"True"}),
        }];
        normalize_tool_call_booleans(&tools, &mut provider_calls, Some(&mut parsed_calls));
        let normalized: serde_json::Value =
            serde_json::from_str(&provider_calls[0].arguments).unwrap();
        assert_eq!(normalized["quiet"], serde_json::json!(true));
        assert_eq!(normalized["condition"], serde_json::json!("True"));
        assert_eq!(parsed_calls[0].arguments["quiet"], serde_json::json!(true));
    }
}
