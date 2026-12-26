//! Real `pi-ai` data-plane bridge runtime with native Shenko engine control plane.
//!
//! Splits provider execution cleanly into two orthogonal planes:
//!
//! * **Control plane (native Rust, in-process):**
//!   - Direct engine telemetry via [`crate::capability::probe_http_backend`]
//!     (`/v1/models`, Prometheus `/metrics` `vllm:cache_config_info` KV block
//!     geometry, 1Cat `/v1/sm70/acceleration`) feeding `Broker::adopt_capabilities`
//!     and `ResourceDomain` / `KvPoolState`.
//!   - Sealed [`ProviderBinding::Profile`] validation, image/Anthropic wire
//!     preflight, declared-only effort resolution (`resolve_declared_effort`),
//!     and honest [`ProviderCapabilityDeclaration`].
//! * **Data plane (pluggable real `pi-ai` subprocess over JSONL stdio):**
//!   - Delegates cross-provider wire dialect smoothing and SSE parsing to real
//!     `pi-ai` (`@earendil-works/pi-ai` or `@mariozechner/pi-ai`) via
//!     `scripts/providers/pi-ai-bridge.mjs`.
//!   - Passes Shenko's sealed `native_options` (including KV residency fields
//!     such as `cache_salt`, `kv_transfer_params`, and `prompt_cache_key`)
//!     through `pi-ai`'s `onPayload` hook with fail-closed reserved-field
//!     collision checks before any HTTP call.
//!   - Preserves verbatim reasoning deltas (#409), raw unsubtracted
//!     `input_tokens` (§13.5), undeclared `cache_read_tokens = None`, allowlisted
//!     `anthropic-ratelimit-*` headers, and fail-closed `TerminationKind::Unknown`
//!     on bridge crash, timeout, or incomplete stream.

use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tracing::{debug, instrument, warn};

use crate::anthropic_rules::{
    ANTHROPIC_API_VERSION, ProviderCitation, validate_messages as validate_anthropic_messages,
    validate_native_options as validate_anthropic_native_options,
};
use crate::capability::{
    BackendCapabilitySnapshot, CacheSurfaces, DeclaredCapability, ProviderCapabilityDeclaration,
    QuotaSurfaces, probe_http_backend,
};
use crate::compat::{
    ApiProtocol, ProviderCompat, ProviderHttpError, build_http_client, resolve_declared_effort,
};
use crate::profile::{
    AuthBinding, AuthMethod, BackendFamily, ProviderProfile, SamplingCapabilities, TransportKind,
    UsageFieldMapping,
};
use crate::registry::{ProviderRuntime, TokenCount};
use crate::request::{
    DEFAULT_LOCAL_REQUEST_TIMEOUT_MS, DEFAULT_MAX_TOKENS, InferenceMessage, InferencePart,
    InferencePayload, InferenceRequest, InferenceResponse, ProviderBinding, ProviderRejection,
    ProviderWireError, TokenUsage, base64_image_bytes, validate_image_part,
};
use crate::stream::{BoundedStreamPublisher, StreamEvent, StreamOutcome};

const BRIDGE_SCHEMA_VERSION: u32 = 1;
const MAX_BRIDGE_TIMEOUT_MS: u64 = 86_400_000;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const CORE_RESERVED_ENVELOPE_KEYS: &[&str] = &[
    "model",
    "messages",
    "stream",
    "max_tokens",
    "max_completion_tokens",
    "tools",
    "system",
    "input",
    "contents",
];

/// Configuration for launching the real `pi-ai` data-plane bridge process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PiAiBridgeConfig {
    /// Program and leading arguments (e.g. `["node", "scripts/providers/pi-ai-bridge.mjs"]`).
    pub command: Vec<String>,
    /// Optional explicit `pi-ai` module specifier or file path passed via
    /// `SHENKO_PI_AI_MODULE` (defaults to auto-resolving `@earendil-works/pi-ai`
    /// then `@mariozechner/pi-ai`).
    pub pi_ai_module: Option<String>,
    /// Additional non-secret environment variables forwarded to the bridge.
    pub extra_env: BTreeMap<String, String>,
    /// Finite wall-clock observation limit per request in milliseconds.
    pub timeout_ms: u64,
    /// Whether the direct Rust engine probe accepts invalid TLS certificates.
    pub allow_invalid_certs: bool,
}

impl PiAiBridgeConfig {
    /// Launch the Node ESM bridge script (`scripts/providers/pi-ai-bridge.mjs`).
    pub fn node_script(script_path: impl Into<String>) -> Self {
        Self {
            command: vec!["node".to_string(), script_path.into()],
            pi_ai_module: None,
            extra_env: BTreeMap::new(),
            timeout_ms: DEFAULT_LOCAL_REQUEST_TIMEOUT_MS,
            allow_invalid_certs: false,
        }
    }

    /// Launch the bridge with an explicit Node executable and script path.
    pub fn with_node_binary(node_bin: impl Into<String>, script_path: impl Into<String>) -> Self {
        Self {
            command: vec![node_bin.into(), script_path.into()],
            pi_ai_module: None,
            extra_env: BTreeMap::new(),
            timeout_ms: DEFAULT_LOCAL_REQUEST_TIMEOUT_MS,
            allow_invalid_certs: false,
        }
    }

    pub fn with_pi_ai_module(mut self, module: impl Into<String>) -> Self {
        self.pi_ai_module = Some(module.into());
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Result<Self> {
        ensure!(
            (1..=MAX_BRIDGE_TIMEOUT_MS).contains(&timeout_ms),
            "pi-ai bridge timeout must be 1..={MAX_BRIDGE_TIMEOUT_MS} milliseconds"
        );
        self.timeout_ms = timeout_ms;
        Ok(self)
    }

    pub fn with_insecure_certs(mut self, allow: bool) -> Self {
        self.allow_invalid_certs = allow;
        self
    }

    pub fn validate(&self) -> Result<()> {
        let program = self
            .command
            .first()
            .map(String::as_str)
            .unwrap_or_default();
        ensure!(
            !program.trim().is_empty(),
            "pi-ai bridge command must specify a non-empty executable"
        );
        ensure!(
            (1..=MAX_BRIDGE_TIMEOUT_MS).contains(&self.timeout_ms),
            "pi-ai bridge timeout must be 1..={MAX_BRIDGE_TIMEOUT_MS} milliseconds"
        );
        Ok(())
    }
}

pub(crate) fn auth_for(method: AuthMethod, key: Option<&str>, key_header: &str) -> AuthBinding {
    let fingerprint = key.map(|key| shenko_types::object::Digest::blake3(key.as_bytes()).0);
    match method {
        AuthMethod::Bearer => AuthBinding::bearer(fingerprint),
        AuthMethod::ApiKeyHeader => AuthBinding { method, header: key_header.into(), credential_fingerprint: fingerprint },
        AuthMethod::None => AuthBinding::none(),
    }
}

/// Provider runtime combining Shenko's native Rust engine/KV telemetry probe
/// with a real `pi-ai` data-plane bridge process.
#[derive(Debug, Clone)]
pub struct PiAiBridgeProvider {
    profile: ProviderProfile,
    api_key: Option<String>,
    config: PiAiBridgeConfig,
}

impl PiAiBridgeProvider {
    pub fn new(
        profile: ProviderProfile,
        api_key: Option<String>,
        config: PiAiBridgeConfig,
    ) -> Result<Self> {
        profile.validate()?;
        config.validate()?;
        Ok(Self {
            profile,
            api_key,
            config,
        })
    }

    /// Build a bridge-backed provider from environment variables when
    /// `SHENKO_PI_AI_BRIDGE_SCRIPT` is configured.
    ///
    /// Environment variables:
    /// - `SHENKO_PI_AI_BRIDGE_SCRIPT` (required): path to `pi-ai-bridge.mjs`
    /// - `SHENKO_PI_AI_BASE_URL` or `SHENKO_LOCAL_MODEL_URL` (required)
    /// - `SHENKO_PI_AI_MODEL` or `SHENKO_LOCAL_MODEL` (required)
    /// - `SHENKO_PI_AI_NODE` (optional, default `"node"`)
    /// - `SHENKO_PI_AI_MODULE` (optional, overrides `@earendil-works/pi-ai` lookup)
    /// - `SHENKO_PI_AI_API_KEY` or `SHENKO_LOCAL_MODEL_API_KEY` (optional)
    /// - `SHENKO_PI_AI_PROTOCOL` (optional: `openai_completions` | `openai_responses` | `anthropic_messages` | `google_generative_ai`)
    /// - `SHENKO_PI_AI_BACKEND_FAMILY` (optional: `openai_compatible` | `vllm` | `one_cat` | `ninfer` | `strata` | `anthropic`)
    /// - `SHENKO_PI_AI_TIMEOUT_MS` (optional, integer ms)
    pub fn from_env() -> Result<Self> {
        let script = std::env::var("SHENKO_PI_AI_BRIDGE_SCRIPT")
            .context("SHENKO_PI_AI_BRIDGE_SCRIPT is required for PiAiBridgeProvider::from_env")?;
        let base_url = std::env::var("SHENKO_PI_AI_BASE_URL")
            .or_else(|_| std::env::var("SHENKO_LOCAL_MODEL_URL"))
            .context("SHENKO_PI_AI_BASE_URL (or SHENKO_LOCAL_MODEL_URL) is required")?;
        let model = std::env::var("SHENKO_PI_AI_MODEL")
            .or_else(|_| std::env::var("SHENKO_LOCAL_MODEL"))
            .context("SHENKO_PI_AI_MODEL (or SHENKO_LOCAL_MODEL) is required")?;
        ensure!(!model.trim().is_empty(), "SHENKO_PI_AI_MODEL must not be empty");

        let api_key = std::env::var("SHENKO_PI_AI_API_KEY")
            .or_else(|_| std::env::var("SHENKO_LOCAL_MODEL_API_KEY"))
            .ok()
            .filter(|key| !key.is_empty());
        let backend_family = match std::env::var("SHENKO_PI_AI_BACKEND_FAMILY")
            .ok()
            .as_deref()
        {
            Some("vllm") => BackendFamily::Vllm,
            Some("one_cat") | Some("1cat") => BackendFamily::OneCat,
            Some("ninfer") => BackendFamily::NInfer,
            Some("strata") => BackendFamily::Strata,
            Some("anthropic") => BackendFamily::Anthropic,
            Some("openai_compatible") | None => BackendFamily::OpenAiCompatible,
            Some(other) => BackendFamily::Other(other.to_string()),
        };

        let api_protocol = match std::env::var("SHENKO_PI_AI_PROTOCOL").ok().as_deref() {
            Some("openai_completions") => Some(ApiProtocol::OpenAiCompletions),
            Some("openai_responses") => Some(ApiProtocol::OpenAiResponses),
            Some("anthropic_messages") => Some(ApiProtocol::AnthropicMessages),
            Some("google_generative_ai") => Some(ApiProtocol::GoogleGenerativeAi),
            None => None,
            Some(other) => {
                return Err(anyhow!(
                    "unsupported SHENKO_PI_AI_PROTOCOL value {other:?}"
                ));
            }
        };

        let is_anthropic = matches!(api_protocol, Some(ApiProtocol::AnthropicMessages))
            || matches!(backend_family, BackendFamily::Anthropic);
        let method = match (&api_key, is_anthropic) {
            (None, _) => AuthMethod::None,
            (Some(_), true) => AuthMethod::ApiKeyHeader,
            (Some(_), false) => AuthMethod::Bearer,
        };
        let profile_id = format!("pi_ai.{}", backend_family.as_str());
        let profile = Self::http_profile(&profile_id, base_url, model, backend_family, api_protocol,
            auth_for(method, api_key.as_deref(), "x-api-key"), "unclassified.pi_ai");
        Self::configured(profile, api_key, script)
    }

    pub(crate) fn configured(mut profile: ProviderProfile, api_key: Option<String>, script: String) -> Result<Self> {
        let node_bin = std::env::var("SHENKO_PI_AI_NODE").unwrap_or_else(|_| "node".to_string());
        let mut config = PiAiBridgeConfig::with_node_binary(node_bin, script)
            .with_insecure_certs(std::env::var("SHENKO_LOCAL_INSECURE").as_deref() == Ok("1"));
        if let Ok(module) = std::env::var("SHENKO_PI_AI_MODULE")
            && !module.trim().is_empty()
        {
            config = config.with_pi_ai_module(module);
        }
        if let Ok(raw_timeout) = std::env::var("SHENKO_PI_AI_TIMEOUT_MS").or_else(|_| std::env::var("SHENKO_LOCAL_MODEL_REQUEST_TIMEOUT_MS")) {
            let timeout_ms: u64 = raw_timeout
                .parse()
                .context("SHENKO_PI_AI_TIMEOUT_MS must be integer milliseconds")?;
            config = config.with_timeout_ms(timeout_ms)?;
        }
        profile.local_request_timeout_ms = Some(config.timeout_ms);
        Self::new(profile, api_key, config)
    }

    pub(crate) fn http_profile(profile_id: &str, base_url: String, model: String, backend_family: BackendFamily,
        api_protocol: Option<ApiProtocol>, auth: AuthBinding, domain: &str) -> ProviderProfile {
        let is_anthropic = matches!(api_protocol, Some(ApiProtocol::AnthropicMessages))
            || matches!(backend_family, BackendFamily::Anthropic);
        let usage = if is_anthropic {
            UsageFieldMapping {
                input_tokens_path: Some("usage.input_tokens".into()),
                output_tokens_path: Some("usage.output_tokens".into()),
                cache_read_tokens_path: Some("usage.cache_read_input_tokens".into()),
                cache_write_tokens_path: Some("usage.cache_creation_input_tokens".into()),
            }
        } else {
            UsageFieldMapping {
                input_tokens_path: Some("usage.prompt_tokens".into()),
                output_tokens_path: Some("usage.completion_tokens".into()),
                cache_read_tokens_path: Some("usage.prompt_tokens_details.cached_tokens".into()),
                cache_write_tokens_path: None,
            }
        };

        ProviderProfile {
            profile_id: profile_id.into(),
            revision: 1,
            backend_family,
            transport: TransportKind::Stdio,
            endpoint_origin: base_url,
            model_id: model,
            api_version: is_anthropic.then(|| ANTHROPIC_API_VERSION.to_string()),
            sdk: Some(crate::profile::SdkBinding { name: "@earendil-works/pi-ai".into(), version: "1.7.0".into(),
                default_auth: if is_anthropic { AuthMethod::ApiKeyHeader } else { AuthMethod::Bearer } }),
            request_schema_revision: 1,
            response_schema_revision: 1,
            gateway_profile: None,
            beta_features: Vec::new(),
            sampling: SamplingCapabilities::default(),
            auth,
            usage,
            native_namespaces: Vec::new(),
            resource_domain_id: domain.into(),
            engine_incarnation: None,
            default_max_tokens: DEFAULT_MAX_TOKENS,
            serializer_revision: 2,
            local_request_timeout_ms: None,
            process_generation: None,
            api_protocol,
            compat: None,
        }
    }

    pub fn with_compat(mut self, compat: ProviderCompat) -> Result<Self> {
        self.profile = self.profile.with_compat(compat);
        self.profile.validate()?;
        Ok(self)
    }

    fn validate_binding(&self, request: &InferenceRequest) -> Result<()> {
        let ProviderBinding::Profile { profile, prepared } = &request.provider_binding else {
            return Err(ProviderWireError::BindingMismatch.into());
        };
        if prepared.is_some() {
            return Err(ProviderWireError::BindingMismatch.into());
        }
        if !self.profile.matches_except_model(profile) {
            return Err(ProviderWireError::BindingMismatch.into());
        }
        Ok(())
    }

    /// Validate local sealed-envelope invariants before spawning the Node bridge.
    fn validate_preflight(&self, request: &InferenceRequest) -> Result<()> {
        self.validate_binding(request)?;
        for message in &request.payload.messages {
            for part in &message.parts {
                if let InferencePart::Image { media_type, bytes } = part {
                    validate_image_part(media_type, bytes)?;
                }
                if matches!(part, InferencePart::Video { .. }) {
                    return Err(ProviderWireError::InvalidImagePart("the bridge has no video part".into()).into());
                }
            }
        }
        if ApiProtocol::from_profile(&self.profile) == ApiProtocol::AnthropicMessages {
            let api_version = self
                .profile
                .api_version
                .as_deref()
                .unwrap_or(ANTHROPIC_API_VERSION);
            validate_anthropic_messages(&request.payload.messages, api_version)
                .map_err(|violation| ProviderWireError::MessageRule(violation.to_string()))?;
            validate_anthropic_native_options(&request.payload.native_options, api_version)?;
        } else {
            for key in request.payload.native_options.keys() {
                if CORE_RESERVED_ENVELOPE_KEYS.contains(&key.as_str()) {
                    return Err(ProviderWireError::ReservedOption(key.clone()).into());
                }
            }
        }
        Ok(())
    }

    fn build_bridge_request(
        &self,
        payload: &InferencePayload,
        model: &str,
        mode: &'static str,
    ) -> BridgeRequest {
        let protocol = ApiProtocol::from_profile(&self.profile);
        let auth_method = self.profile.effective_auth();
        let max_tokens = self.binding().effective_wire_max_tokens(payload.max_tokens);
        BridgeRequest {
            schema_version: BRIDGE_SCHEMA_VERSION,
            mode: mode.to_string(),
            model: model.to_string(),
            base_url: self
                .profile
                .endpoint_origin
                .trim_end_matches('/')
                .to_string(),
            api_protocol: protocol.as_str(),
            backend_family: self.profile.backend_family.as_str().to_string(),
            api_version: self.profile.api_version.clone(),
            auth_method,
            auth_header: self.profile.auth.header.clone(),
            compat: self.profile.compat.as_deref().cloned(),
            has_cache_read_mapping: self.profile.usage.cache_read_tokens_path.is_some(),
            has_cache_write_mapping: self.profile.usage.cache_write_tokens_path.is_some(),
            system_prompt: payload.system_prompt.clone(),
            messages: payload
                .messages
                .iter()
                .map(BridgeMessage::from_inference)
                .collect(),
            max_tokens,
            tools: payload.tools.clone(),
            native_options: payload.native_options.clone(),
        }
    }

    async fn execute_bridge(
        &self,
        request: &InferenceRequest,
        mode: &'static str,
        publisher: Option<&BoundedStreamPublisher>,
    ) -> Result<BridgeRunOutcome> {
        self.validate_preflight(request)?;
        let model = request.provider_binding.model();
        let bridge_request = self.build_bridge_request(&request.payload, model, mode);
        let serialized_request = serde_json::to_string(&bridge_request)?;

        let (program, args) = self
            .config
            .command
            .split_first()
            .ok_or_else(|| anyhow!("pi-ai bridge command is empty"))?;

        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in &self.config.extra_env {
            cmd.env(key, value);
        }
        if let Some(module) = &self.config.pi_ai_module {
            cmd.env("SHENKO_PI_AI_MODULE", module);
        }
        match &self.api_key {
            Some(key) => {
                cmd.env("SHENKO_PI_AI_API_KEY", key);
            }
            None => {
                cmd.env_remove("SHENKO_PI_AI_API_KEY");
            }
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to spawn pi-ai bridge executable {program:?}"))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("pi-ai bridge stdin pipe unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("pi-ai bridge stdout pipe unavailable"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("pi-ai bridge stderr pipe unavailable"))?;

        let window = Duration::from_millis(self.config.timeout_ms);
        let mut progress = crate::compat::StreamProgressDeadline::new(if publisher.is_some() {
            crate::compat::stream_idle_window(Some(window))
        } else { window });
        progress.wait(async {
            stdin.write_all(serialized_request.as_bytes()).await?;
            stdin.write_all(b"\n").await?;
            stdin.shutdown().await?;
            Ok::<(), std::io::Error>(())
        }).await??;
        drop(stdin);

        let mut stdout_lines = BufReader::new(stdout).lines();
        let mut stderr_bytes: Vec<u8> = Vec::new();
        let mut stderr_buf = [0u8; 1024];
        let mut stderr_open = true;

        let mut streamed_content = String::new();
        let mut streamed_reasoning = String::new();
        let mut streamed_tool_calls: std::collections::BTreeMap<u32, crate::request::ProviderToolCall> =
            std::collections::BTreeMap::new();
        let mut latest_usage: Option<TokenUsage> = None;
        let mut done_payload: Option<BridgeDone> = None;
        let mut events: u64 = 0;
        let mut batches: u64 = 0;

        loop {
            tokio::select! {
                _line = progress.wait(stdout_lines.next_line()) => {
                    let Some(line) = _line?? else {
                        break;
                    };
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let event: BridgeEvent = serde_json::from_str(trimmed)
                        .context("pi-ai bridge emitted invalid JSONL frame")?;
                    match event {
                        BridgeEvent::TextDelta { text } => {
                            if !text.is_empty() { progress.renew(); }
                            streamed_content.push_str(&text);
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(StreamEvent::TextDelta { text }, now_ms())?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::ReasoningDelta { text } => {
                            if !text.is_empty() { progress.renew(); }
                            streamed_reasoning.push_str(&text);
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(StreamEvent::ReasoningDelta { text }, now_ms())?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::ToolUseStart { index, id, name } => {
                            let entry = streamed_tool_calls.entry(index).or_insert_with(|| {
                                crate::request::ProviderToolCall {
                                    id: String::new(),
                                    name: String::new(),
                                    arguments: String::new(),
                                }
                            });
                            ensure!((entry.id.is_empty() || id.is_empty() || id == entry.id)
                                && (entry.name.is_empty() || name.is_empty() || name == entry.name),
                                "pi-ai bridge changed an active tool identity");
                            if (!id.is_empty() && id != entry.id) || (!name.is_empty() && name != entry.name) { progress.renew(); }
                            if !id.is_empty() {
                                entry.id = id.clone();
                            }
                            if !name.is_empty() {
                                entry.name = name.clone();
                            }
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(
                                    StreamEvent::ToolUseStart { index, id, name },
                                    now_ms(),
                                )?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::ToolUseDelta { index, partial_json } => {
                            let entry = streamed_tool_calls.entry(index).or_insert_with(|| {
                                crate::request::ProviderToolCall {
                                    id: String::new(),
                                    name: String::new(),
                                    arguments: String::new(),
                                }
                            });
                            if !partial_json.is_empty() { progress.renew(); }
                            entry.arguments.push_str(&partial_json);
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(
                                    StreamEvent::ToolUseDelta { index, partial_json },
                                    now_ms(),
                                )?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::ToolUseStop { index } => {
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(StreamEvent::ToolUseStop { index }, now_ms())?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::Usage { usage } => {
                            let sanitized = sanitize_usage(&self.profile, usage);
                            latest_usage = Some(sanitized.clone());
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(StreamEvent::Usage { usage: sanitized }, now_ms())?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::Warning { code, detail } => {
                            events += 1;
                            if let Some(pub_sink) = publisher {
                                pub_sink.push(StreamEvent::Warning { code, detail }, now_ms())?;
                                batches += 1;
                            }
                        }
                        BridgeEvent::WireError { code, detail } => {
                            return Err(map_bridge_wire_error(&code, detail).into());
                        }
                        BridgeEvent::HttpRejection {
                            http_status,
                            raw_body,
                            ratelimit_headers,
                        } => {
                            let headers = filter_quota_headers(ratelimit_headers);
                            if let Ok(status) = reqwest::StatusCode::from_u16(http_status)
                                && let Some(rejection) = ProviderRejection::from_status_with_body(
                                    status,
                                    headers,
                                    raw_body.clone(),
                                )
                            {
                                return Err(rejection.into());
                            }
                            return Err(ProviderHttpError {
                                provider: "pi-ai bridge",
                                http_status,
                                raw_body,
                            }
                            .into());
                        }
                        BridgeEvent::HttpError {
                            http_status,
                            raw_body,
                        } => {
                            return Err(ProviderHttpError {
                                provider: "pi-ai bridge",
                                http_status,
                                raw_body,
                            }
                            .into());
                        }
                        BridgeEvent::Done(done) => {
                            if !done.stop_reason.is_empty() {
                                events += 1;
                                if let Some(pub_sink) = publisher {
                                    pub_sink.push(
                                        StreamEvent::MessageStop {
                                            stop_reason: done.stop_reason.clone(),
                                        },
                                        now_ms(),
                                    )?;
                                    batches += 1;
                                }
                            }
                            ensure!(done_payload.is_none(), "pi-ai bridge sent duplicate terminals");
                            done_payload = Some(*done);
                        }
                    }
                }
                _read = stderr.read(&mut stderr_buf), if stderr_open => {
                    match _read {
                        Ok(0) | Err(_) => stderr_open = false,
                        Ok(n) => {
                            let remaining = MAX_STDERR_BYTES.saturating_sub(stderr_bytes.len());
                            if remaining > 0 {
                                stderr_bytes.extend_from_slice(&stderr_buf[..n.min(remaining)]);
                            }
                        }
                    }
                }
            }
        }

        let status = progress.wait(child.wait()).await??;
        let stderr_note = String::from_utf8_lossy(&stderr_bytes);
        if !stderr_note.trim().is_empty() {
            debug!(
                exit_code = ?status.code(),
                stderr_bytes = stderr_bytes.len(),
                "pi-ai bridge wrote stderr diagnostics"
            );
        }

        let Some(done) = done_payload else {
            warn!(
                exit_code = ?status.code(),
                "pi-ai bridge ended without terminal done event"
            );
            return Err(anyhow!(
                "pi-ai bridge exited ({status}) without a terminal done event"
            ));
        };
        if !status.success() {
            return Err(anyhow!(
                "pi-ai bridge exited with non-zero status ({status}) after done event"
            ));
        }

        let content = if !streamed_content.is_empty() {
            streamed_content
        } else {
            done.content.unwrap_or_default()
        };
        let reasoning = if !streamed_reasoning.is_empty() {
            Some(streamed_reasoning)
        } else {
            done.reasoning.filter(|text| !text.is_empty())
        };
        let usage = done
            .usage
            .map(|usage| sanitize_usage(&self.profile, usage))
            .or(latest_usage);
        let ratelimit_headers = filter_quota_headers(done.ratelimit_headers);

        let response = InferenceResponse {
            content,
            reasoning,
            stop_reason: done.stop_reason,
            raw_response: done.raw_response,
            usage,
            ratelimit_headers,
            citations: done.citations,
            tool_calls: done.tool_calls.unwrap_or_else(|| streamed_tool_calls.into_values().collect()),
        };
        Ok(BridgeRunOutcome {
            response,
            events,
            batches,
        })
    }
}

#[async_trait::async_trait]
impl ProviderRuntime for PiAiBridgeProvider {
    fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    fn binding(&self) -> ProviderBinding {
        self.profile.binding()
    }

    fn accepts_model(&self, _model: &str) -> bool {
        true
    }

    fn declaration(&self) -> ProviderCapabilityDeclaration {
        ProviderCapabilityDeclaration {
            streaming: DeclaredCapability::implemented(),
            cache: CacheSurfaces {
                cache_read_accounting: if self.profile.usage.cache_read_tokens_path.is_some() {
                    DeclaredCapability::implemented()
                } else {
                    DeclaredCapability::UNDECLARED
                },
                ..CacheSurfaces::UNDECLARED
            },
            quota: if matches!(self.profile.backend_family, BackendFamily::Anthropic) {
                QuotaSurfaces {
                    api_headers: DeclaredCapability::implemented(),
                    ..QuotaSurfaces::UNDECLARED
                }
            } else {
                QuotaSurfaces::UNDECLARED
            },
        }
    }

    fn resolve_effort(&self, requested: &str) -> Option<crate::effort::ProviderEffort> {
        // §13.6 / §13.7 honesty: never allow pi-ai URL/model heuristics to
        // authorize billable effort levels.
        resolve_declared_effort(&self.profile, requested)
    }

    #[instrument(skip(self, request))]
    async fn complete(&self, request: &InferenceRequest) -> Result<InferenceResponse> {
        Ok(self.execute_bridge(request, "complete", None).await?.response)
    }

    #[instrument(skip(self, request, publisher))]
    async fn stream(
        &self,
        request: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
    ) -> Result<StreamOutcome> {
        let outcome = self
            .execute_bridge(request, "stream", Some(publisher))
            .await?;
        Ok(StreamOutcome {
            response: outcome.response,
            events: outcome.events,
            batches: outcome.batches,
        })
    }

    async fn complete_cancellable(
        &self,
        request: &InferenceRequest,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<InferenceResponse> {
        if stop.is_cancelled() {
            return Err(crate::execution::LocalObservationStopped.into());
        }
        tokio::select! {
            biased;
            _result = self.complete(request) => _result,
            _ = stop.cancelled() => Err(crate::execution::LocalObservationStopped.into()),
        }
    }

    async fn stream_cancellable(
        &self,
        request: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
        stop: &tokio_util::sync::CancellationToken,
    ) -> Result<StreamOutcome> {
        if stop.is_cancelled() {
            return Err(crate::execution::LocalObservationStopped.into());
        }
        tokio::select! {
            biased;
            _result = self.stream(request, publisher) => _result,
            _ = stop.cancelled() => Err(crate::execution::LocalObservationStopped.into()),
        }
    }

    async fn count_tokens(&self, request: &InferenceRequest) -> Result<TokenCount> {
        self.validate_binding(request)?;
        Err(anyhow!("token counting is not available on this binding"))
    }

    async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
        self.probe_scope(crate::ProbeScope::Full).await
    }

    async fn engine_load(&self, model: &str) -> Option<crate::capability::EngineLoad> {
        let client = build_http_client(self.config.timeout_ms, self.config.allow_invalid_certs).ok()?;
        crate::capability::engine_load(&client, &self.profile, &self.profile.endpoint_origin, self.api_key.as_deref(), model).await
    }

    async fn probe_scope(&self, scope: crate::ProbeScope) -> Result<BackendCapabilitySnapshot> {
        // Engine telemetry & KV slot discovery run directly in Rust against the
        // backend control plane (`/v1/models`, `/metrics`, 1Cat diagnostics),
        // independent of the `pi-ai` inference data plane.
        let client = build_http_client(self.config.timeout_ms, self.config.allow_invalid_certs)?;
        probe_http_backend(
            &client,
            &self.profile,
            &self.profile.endpoint_origin,
            self.api_key.as_deref(),
            scope,
        )
        .await
    }
}

struct BridgeRunOutcome {
    response: InferenceResponse,
    events: u64,
    batches: u64,
}

#[derive(Debug, Serialize)]
struct BridgeRequest {
    schema_version: u32,
    mode: String,
    model: String,
    base_url: String,
    api_protocol: &'static str,
    backend_family: String,
    api_version: Option<String>,
    auth_method: AuthMethod,
    auth_header: String,
    compat: Option<ProviderCompat>,
    has_cache_read_mapping: bool,
    has_cache_write_mapping: bool,
    system_prompt: String,
    messages: Vec<BridgeMessage>,
    max_tokens: Option<u64>,
    tools: Vec<serde_json::Value>,
    native_options: BTreeMap<String, serde_json::Value>,
}

#[derive(Debug, Serialize)]
struct BridgeMessage {
    role: String,
    parts: Vec<BridgePart>,
}

impl BridgeMessage {
    fn from_inference(message: &InferenceMessage) -> Self {
        Self {
            role: message.role.clone(),
            parts: message.parts.iter().map(BridgePart::from_inference).collect(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum BridgePart {
    ToolCall { id: String, name: String, arguments: serde_json::Value },
    ToolResult { tool_call_id: String, tool_name: String, content: String, is_error: bool },
    Thinking { text: String },
    Text {
        text: String,
    },
    Image {
        media_type: String,
        data_base64: String,
    },
    Video {
        media_type: String,
        frames_base64: Vec<String>,
    },
    Document {
        source: String,
        media_type: Option<String>,
        title: Option<String>,
        citations_enabled: bool,
    },
    Citation {
        text: String,
        cited_text: String,
        document_index: Option<u32>,
        document_title: Option<String>,
    },
    SearchResult {
        source: String,
        title: Option<String>,
        content: String,
        citations_enabled: bool,
    },
}

impl BridgePart {
    fn from_inference(part: &InferencePart) -> Self {
        match part {
            InferencePart::ToolCall { id, name, arguments } => Self::ToolCall {
                id: id.clone(), name: name.clone(), arguments: arguments.clone(),
            },
            InferencePart::ToolResult { tool_call_id, tool_name, content, is_error } => Self::ToolResult {
                tool_call_id: tool_call_id.clone(), tool_name: tool_name.clone(), content: content.clone(), is_error: *is_error,
            },
            InferencePart::Text { text } => Self::Text { text: text.clone() },
            InferencePart::Thinking { text } => Self::Thinking { text: text.clone() },
            InferencePart::Image { media_type, bytes } => Self::Image {
                media_type: media_type.clone(),
                data_base64: base64_image_bytes(bytes),
            },
            InferencePart::Video { media_type, frames } => Self::Video {
                media_type: media_type.clone(),
                frames_base64: frames.iter().map(|frame| base64_image_bytes(frame)).collect(),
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

#[derive(Debug, Deserialize)]
struct BridgeDone {
    #[serde(default)]
    tool_calls: Option<Vec<crate::request::ProviderToolCall>>,
    stop_reason: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    usage: Option<TokenUsage>,
    #[serde(default)]
    raw_response: String,
    #[serde(default)]
    ratelimit_headers: Vec<(String, String)>,
    #[serde(default)]
    citations: Vec<ProviderCitation>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum BridgeEvent {
    TextDelta {
        text: String,
    },
    ReasoningDelta {
        text: String,
    },
    ToolUseStart {
        index: u32,
        id: String,
        name: String,
    },
    ToolUseDelta {
        index: u32,
        partial_json: String,
    },
    ToolUseStop {
        index: u32,
    },
    Usage {
        usage: TokenUsage,
    },
    Warning {
        code: String,
        detail: Option<String>,
    },
    Done(Box<BridgeDone>),
    HttpRejection {
        http_status: u16,
        #[serde(default)]
        raw_body: Option<String>,
        #[serde(default)]
        ratelimit_headers: Vec<(String, String)>,
    },
    HttpError {
        http_status: u16,
        #[serde(default)]
        raw_body: Option<String>,
    },
    WireError {
        code: String,
        detail: String,
    },
}

fn sanitize_usage(profile: &ProviderProfile, mut usage: TokenUsage) -> TokenUsage {
    if profile.usage.cache_read_tokens_path.is_none() {
        usage.cache_read_tokens = None;
    }
    if profile.usage.cache_write_tokens_path.is_none() {
        usage.cache_write_tokens = None;
    }
    usage
}

fn filter_quota_headers(headers: Vec<(String, String)>) -> Vec<(String, String)> {
    headers
        .into_iter()
        .filter(|(name, _)| name.to_ascii_lowercase().starts_with(crate::QUOTA_HEADER_PREFIX))
        .collect()
}

fn map_bridge_wire_error(code: &str, detail: String) -> ProviderWireError {
    match code {
        "reserved_native_option" => ProviderWireError::ReservedOption(detail),
        "forbidden_sampling" => ProviderWireError::ForbiddenSampling(detail),
        "invalid_image_part" => ProviderWireError::InvalidImagePart(detail),
        "message_rule_violation" => ProviderWireError::MessageRule(detail),
        "provider_binding_mismatch" => ProviderWireError::BindingMismatch,
        _ => ProviderWireError::MessageRule(format!("{code}: {detail}")),
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
