//! Anthropic Claude API provider — PV01–PV06.
//!
//! The wire contract is the Anthropic Messages API. The rules of the bound
//! API version — the forbidden sampling keys, the role and citation limits —
//! are applied to every path that renders a request: ordinary messages,
//! streaming, token counting and Batch. The credential method is a property
//! of the binding, so the same account is used the same way on every path.
use anyhow::{Result, anyhow};
#[cfg(test)]
use std::collections::BTreeMap;
use tracing::{info, instrument};

use crate::anthropic_rules::{
    ANTHROPIC_API_VERSION, AnthropicRuleViolation, validate_messages,
};
use crate::capability::{
    BackendCapabilitySnapshot, CacheSurfaces, CapacityEntry, CapacityUnit, DeclaredCapability,
    ProviderCapabilityDeclaration, QuotaSurfaces, classify_operations,
};
use crate::compat::{
    AnthropicMessagesCompat, ProviderAdapter, ProviderCompat, apply_extra_headers,
    apply_profile_auth, check_http_response, drive_sse_stream, resolve_declared_effort,
};
use crate::profile::{
    AuthBinding, AuthMethod, BackendFamily, ProviderProfile, SamplingCapabilities, TransportKind,
    UsageFieldMapping,
};
use crate::registry::{ProviderRuntime, TokenCount};
use crate::request::{
    InferencePayload, InferenceRequest, InferenceResponse, ProviderBinding, ProviderWireError,
};
use crate::stream::{BoundedStreamPublisher, StreamOutcome};

const DEFAULT_MODEL: &str = "claude-opus-5-5";
pub(crate) const SERIALIZER_REVISION: u32 = 3;

/// How this provider seals its binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BindingShape {
    /// The historical Anthropic binding. It stays byte-compatible with the
    /// sealed history that already exists.
    Historical,
    /// The open profile binding, used when the deployment needs a gateway, a
    /// different credential method or another API version.
    Profile,
}

/// A configured Anthropic binding.
#[derive(Debug, Clone)]
pub struct AnthropicProvider {
    profile: ProviderProfile,
    api_key: String,
    shape: BindingShape,
}

impl AnthropicProvider {
    pub fn new(api_key: String) -> Self {
        let profile = anthropic_profile(
            "https://api.anthropic.com",
            DEFAULT_MODEL,
            AuthMethod::ApiKeyHeader,
            Some(credential_fingerprint(&api_key)),
            "unclassified.anthropic",
        );
        Self { profile, api_key, shape: BindingShape::Historical }
    }

    /// Build a provider for an explicitly configured endpoint and model.
    pub fn with_endpoint(
        api_key: String,
        base_url: String,
        model: impl Into<String>,
    ) -> Self {
        let model = model.into();
        let profile = anthropic_profile(
            &base_url,
            &model,
            AuthMethod::ApiKeyHeader,
            Some(credential_fingerprint(&api_key)),
            "unclassified.anthropic",
        );
        Self { profile, api_key, shape: BindingShape::Historical }
    }

    /// Build a provider from an open profile. The profile freezes the
    /// transport, the endpoint, the model, the API version and the credential
    /// method that the sealed request will carry.
    pub fn with_profile(profile: ProviderProfile, api_key: String) -> Result<Self> {
        profile.validate()?;
        Ok(Self { profile, api_key, shape: BindingShape::Profile })
    }

    /// The physical resource domain this binding belongs to.
    pub fn with_resource_domain(
        mut self,
        domain_id: impl Into<String>,
        engine_identity: Option<String>,
    ) -> Self {
        self.profile.resource_domain_id = domain_id.into();
        self.profile.engine_incarnation = engine_identity;
        self
    }

    /// Use a different credential method. Newer SDK generations send the API
    /// key as a bearer token; the server still accepts the dedicated header.
    pub fn with_auth_method(mut self, method: AuthMethod) -> Self {
        self.profile.auth.method = method;
        self.profile.auth.header = match method {
            AuthMethod::Bearer => "authorization".into(),
            AuthMethod::ApiKeyHeader => "x-api-key".into(),
            AuthMethod::None => String::new(),
        };
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.profile.model_id = model.into();
        self
    }

    /// Attach explicit `pi-ai`-style Anthropic Messages compatibility overrides
    /// (`Declared` provenance). Switches to `ProviderBinding::Profile` so the
    /// sealed request freezes the exact compat configuration (§47.3).
    pub fn with_compat(mut self, compat: AnthropicMessagesCompat) -> Self {
        self.profile = self
            .profile
            .with_compat(ProviderCompat::AnthropicMessages(compat));
        self.shape = BindingShape::Profile;
        self
    }

    pub fn from_env() -> Option<Self> {
        std::env::var("ANTHROPIC_API_KEY")
            .ok()
            .filter(|key| !key.is_empty())
            .map(Self::new)
    }

    /// The non-secret description of this binding.
    pub fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    /// Non-secret digest of the configured credential. Only equality is ever
    /// checked; the key material itself leaves this struct only as a request
    /// header on the bound endpoint.
    fn credential_fingerprint(&self) -> String {
        credential_fingerprint(&self.api_key)
    }

    /// The sealed non-secret transport contract for this configured provider.
    /// The credential fingerprint makes two different accounts on the same
    /// endpoint/model distinct bindings.
    pub fn binding(&self) -> ProviderBinding {
        match self.shape {
            BindingShape::Historical => ProviderBinding::Anthropic {
                base_url: self.profile.endpoint_origin.clone(),
                model: self.profile.model_id.clone(),
                api_version: ANTHROPIC_API_VERSION.to_string(),
                credential_fingerprint: Some(self.credential_fingerprint()),
                serializer_revision: SERIALIZER_REVISION,
                default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
            },
            BindingShape::Profile => self.profile.binding(),
        }
    }

    fn validate_binding<'a>(&self, req: &'a InferenceRequest) -> Result<&'a ProviderBinding> {
        match &req.provider_binding {
            ProviderBinding::Anthropic {
                base_url,
                model,
                api_version,
                credential_fingerprint,
                serializer_revision,
                default_max_tokens,
            } => {
                if self.shape == BindingShape::Profile || self.profile.compat.is_some() {
                    return Err(ProviderWireError::BindingMismatch.into());
                }
                if base_url != &self.profile.endpoint_origin
                    || api_version != ANTHROPIC_API_VERSION
                    || credential_fingerprint.as_deref() != Some(self.credential_fingerprint().as_str())
                    || *serializer_revision != SERIALIZER_REVISION
                    || *default_max_tokens != crate::request::DEFAULT_MAX_TOKENS
                {
                    return Err(ProviderWireError::BindingMismatch.into());
                }
                // The model is the caller's choice on this transport; the
                // sealed request names the exact one that goes on the wire.
                let _ = model;
            }
            ProviderBinding::Profile { profile, prepared } => {
                if prepared.is_some() {
                    // A prepared implementation generation is executed by its
                    // own adapter, never by the compiled profile runtime.
                    return Err(ProviderWireError::BindingMismatch.into());
                }
                if !self.profile.matches_except_model(profile) {
                    return Err(ProviderWireError::BindingMismatch.into());
                }
            }
            _ => return Err(ProviderWireError::BindingMismatch.into()),
        }
        Ok(&req.provider_binding)
    }

    /// The request headers of this binding. The credential method is bound to
    /// the profile, so every path sends the same identity.
    fn apply_auth(&self, builder: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        apply_profile_auth(builder, &self.profile, Some(&self.api_key))
    }

    fn client(&self) -> Result<reqwest::Client> {
        Ok(reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(120))
            // Inference POSTs are sealed to this endpoint. An automatic 307/308
            // re-send would replay the frozen prompt (and the credential) on a
            // different host while attributing the result to the original
            // endpoint. A redirect is a terminal unknown instead.
            .redirect(reqwest::redirect::Policy::none())
            .build()?)
    }

    /// The rendered request body of one call.
    fn body(
        &self,
        payload: &InferencePayload,
        model: &str,
        stream: bool,
    ) -> Result<serde_json::Value> {
        let adapter = ProviderAdapter::for_profile(&self.profile);
        Ok(adapter.project_request(payload, model, stream)?.body)
    }

    #[instrument(skip(self, req))]
    pub async fn complete(&self, req: &InferenceRequest) -> Result<InferenceResponse> {
        // The request's frozen binding is authoritative; ambient environment or
        // a provider-wide override cannot rewrite an in-flight request.
        self.validate_binding(req)?;
        let model = req.provider_binding.model();
        let adapter = ProviderAdapter::for_profile(&self.profile);
        let projected = adapter.project_request(&req.payload, model, false)?;
        let client = self.client()?;

        let resp = apply_extra_headers(
            self.apply_auth(client.post(adapter.endpoint_url(
                &self.profile.endpoint_origin,
                model,
                false,
            ))),
            &projected.extra_headers,
        )
        .header("content-type", "application/json")
        .json(&projected.body)
        .send()
        .await?;

        let (resp, ratelimit_headers) = check_http_response(resp, "Anthropic API").await?;
        let raw_response = resp.text().await?;
        let parsed = adapter.parse_response(raw_response, ratelimit_headers)?;

        info!(
            model = %self.profile.model_id,
            stop_reason = %parsed.response.stop_reason,
            in_tokens = ?parsed.response.usage.as_ref().and_then(|u| u.input_tokens),
            out_tokens = ?parsed.response.usage.as_ref().and_then(|u| u.output_tokens),
            "inference complete"
        );
        Ok(parsed.response)
    }

    /// Count the tokens one request would send. The same version rules apply
    /// as for the ordinary path.
    pub async fn count_tokens(&self, req: &InferenceRequest) -> Result<TokenCount> {
        self.validate_binding(req)?;
        let mut body = self.body(&req.payload, req.provider_binding.model(), false)?;
        body.as_object_mut().expect("provider request body is a JSON object").remove("max_tokens");
        let client = self.client()?;
        let resp = self
            .apply_auth(client.post(format!(
                "{}/v1/messages/count_tokens",
                self.profile.endpoint_origin.trim_end_matches('/')
            )))
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(anyhow!("Anthropic token count HTTP {status}; outcome unknown"));
        }
        let raw: serde_json::Value = resp.json().await?;
        let input_tokens = raw
            .get("input_tokens")
            .and_then(|value| value.as_u64())
            .ok_or_else(|| anyhow!("provider did not report an input token count"))?;
        Ok(TokenCount { input_tokens, binding: req.provider_binding.clone() })
    }

    /// Submit one Message Batch. Every entry is validated with the same
    /// version rules as an ordinary request, and the batch keeps the binding
    /// it was created with.
    pub async fn submit_batch(
        &self,
        req: &InferenceRequest,
        entries: &[BatchEntry],
    ) -> Result<BatchOutcome> {
        self.validate_binding(req)?;
        let requests: Vec<serde_json::Value> = entries
            .iter()
            .map(|entry| {
                let mut params = self.body(&entry.payload, req.provider_binding.model(), false)?;
                params.as_object_mut().expect("provider request body is a JSON object").remove("stream");
                Ok(serde_json::json!({ "custom_id": entry.custom_id, "params": params }))
            })
            .collect::<Result<_>>()?;
        let body = serde_json::json!({ "requests": requests });
        let client = self.client()?;
        let resp = self
            .apply_auth(client.post(format!(
                "{}/v1/messages/batches",
                self.profile.endpoint_origin.trim_end_matches('/')
            )))
            .header("content-type", "application/json")
            .json(&body)
            .send()
            .await?;
        if !resp.status().is_success() {
            let status = resp.status();
            return Err(anyhow!("Anthropic batch HTTP {status}; outcome unknown"));
        }
        let raw: serde_json::Value = resp.json().await?;
        Ok(BatchOutcome {
            batch_id: raw.get("id").and_then(|value| value.as_str()).unwrap_or_default().to_string(),
            status: raw.get("processing_status").and_then(|value| value.as_str()).unwrap_or_default().to_string(),
        })
    }

    /// Stream one request. The public projection and the durable journal are
    /// fed from the provider's own stream; the terminal receipt is independent
    /// of the caller.
    pub async fn stream(
        &self,
        req: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
    ) -> Result<StreamOutcome> {
        self.validate_binding(req)?;
        let model = req.provider_binding.model();
        let adapter = ProviderAdapter::for_profile(&self.profile);
        let projected = adapter.project_request(&req.payload, model, true)?;
        let client = self.client()?;
        let resp = apply_extra_headers(
            self.apply_auth(client.post(adapter.endpoint_url(
                &self.profile.endpoint_origin,
                model,
                true,
            ))),
            &projected.extra_headers,
        )
        .header("content-type", "application/json")
        .json(&projected.body)
        .send()
        .await?;
        let (resp, ratelimit_headers) = check_http_response(resp, "Anthropic API").await?;
        drive_sse_stream(resp, &adapter, publisher, ratelimit_headers).await
    }
}

/// One entry of a Message Batch.
#[derive(Debug, Clone)]
pub struct BatchEntry {
    pub custom_id: String,
    pub payload: InferencePayload,
}

/// The receipt of a submitted batch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchOutcome {
    pub batch_id: String,
    pub status: String,
}

fn credential_fingerprint(api_key: &str) -> String {
    shenko_types::object::Digest::blake3(api_key.as_bytes()).0
}

/// The Anthropic profile of one configured binding.
fn anthropic_profile(
    base_url: &str,
    model: &str,
    auth_method: AuthMethod,
    fingerprint: Option<String>,
    resource_domain_id: &str,
) -> ProviderProfile {
    ProviderProfile {
        profile_id: "anthropic.messages".into(),
        revision: SERIALIZER_REVISION,
        backend_family: BackendFamily::Anthropic,
        transport: TransportKind::HttpJson,
        endpoint_origin: base_url.to_string(),
        model_id: model.to_string(),
        api_version: Some(ANTHROPIC_API_VERSION.to_string()),
        sdk: None,
        request_schema_revision: SERIALIZER_REVISION,
        response_schema_revision: SERIALIZER_REVISION,
        gateway_profile: None,
        beta_features: Vec::new(),
        sampling: SamplingCapabilities {
            allowed: Vec::new(),
            forbidden: vec!["temperature".into(), "top_p".into(), "top_k".into()],
        },
        auth: AuthBinding {
            method: auth_method,
            header: match auth_method {
                AuthMethod::Bearer => "authorization".into(),
                AuthMethod::ApiKeyHeader => "x-api-key".into(),
                AuthMethod::None => String::new(),
            },
            credential_fingerprint: fingerprint,
        },
        usage: UsageFieldMapping {
            input_tokens_path: Some("usage.input_tokens".into()),
            output_tokens_path: Some("usage.output_tokens".into()),
            cache_read_tokens_path: Some("usage.cache_read_input_tokens".into()),
            cache_write_tokens_path: Some("usage.cache_creation_input_tokens".into()),
        },
        native_namespaces: Vec::new(),
        resource_domain_id: resource_domain_id.to_string(),
        engine_incarnation: None,
        default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
        serializer_revision: SERIALIZER_REVISION,
        process_generation: None,
        api_protocol: None,
        compat: None,
    }
}

#[async_trait::async_trait]
impl ProviderRuntime for AnthropicProvider {
    fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    fn binding(&self) -> ProviderBinding {
        AnthropicProvider::binding(self)
    }

    fn declaration(&self) -> ProviderCapabilityDeclaration {
        // Facts of this implementation, not of the deployment: the Messages
        // SSE path exists here, the allowlisted rate-limit header family is
        // retained with every response, and the usage block carries the
        // cache-read counter the profile maps. Whether this account really
        // returns SSE or rate-limit headers is settled by a real terminal, and
        // the probe can still declare a surface unavailable.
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
            quota: QuotaSurfaces {
                api_headers: DeclaredCapability::implemented(),
                ..QuotaSurfaces::UNDECLARED
            },
        }
    }

    fn accepts_model(&self, _model: &str) -> bool {
        // validate_binding accepts the sealed caller-selected model on this
        // exact transport; complete/stream/count send that model verbatim.
        // The configured model is a default, not a remote model allowlist.
        true
    }

    fn resolve_effort(&self, requested: &str) -> Option<crate::effort::ProviderEffort> {
        // This adapter serializes the pinned Messages API contract. Resolving
        // its exact native value is not a claim of remote model availability
        // or a guaranteed number of generated/thinking tokens.
        resolve_declared_effort(&self.profile, requested)
    }

    async fn complete(&self, request: &InferenceRequest) -> Result<InferenceResponse> {
        AnthropicProvider::complete(self, request).await
    }

    async fn stream(
        &self,
        request: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
    ) -> Result<StreamOutcome> {
        AnthropicProvider::stream(self, request, publisher).await
    }

    async fn complete_cancellable(&self, request: &InferenceRequest,
        stop: &tokio_util::sync::CancellationToken) -> Result<InferenceResponse>
    {
        if stop.is_cancelled() { return Err(crate::execution::LocalObservationStopped.into()); }
        tokio::select! {
            biased;
            _result = Self::complete(self, request) => _result,
            _ = stop.cancelled() => Err(crate::execution::LocalObservationStopped.into()),
        }
    }

    async fn stream_cancellable(&self, request: &InferenceRequest,
        publisher: &BoundedStreamPublisher, stop: &tokio_util::sync::CancellationToken)
        -> Result<StreamOutcome>
    {
        if stop.is_cancelled() { return Err(crate::execution::LocalObservationStopped.into()); }
        tokio::select! {
            biased;
            _result = Self::stream(self, request, publisher) => _result,
            _ = stop.cancelled() => Err(crate::execution::LocalObservationStopped.into()),
        }
    }

    async fn count_tokens(&self, request: &InferenceRequest) -> Result<TokenCount> {
        AnthropicProvider::count_tokens(self, request).await
    }

    async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
        let client = self.client()?;
        let mut evidence: Vec<serde_json::Value> = Vec::new();
        match self
            .apply_auth(client.get(format!(
                "{}/v1/models",
                self.profile.endpoint_origin.trim_end_matches('/')
            )))
            .query(&[("limit", "1000")])
            .send()
            .await
        {
            Ok(response) if response.status().is_success() => {
                let raw = response.text().await?;
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) {
                    evidence.push(value);
                }
            }
            Ok(response) => {
                evidence.push(serde_json::json!({ "probe_error": format!("HTTP {}", response.status()),
                    "probe_endpoint": "/v1/models", "probe_http_status": response.status().as_u16() }));
            }
            Err(error) => {
                evidence.push(serde_json::json!({ "probe_error": error.to_string() }));
            }
        }
        let operations = classify_operations(&self.profile.backend_family, &evidence);
        Ok(BackendCapabilitySnapshot {
            capability_id: format!("{}/{}", self.profile.profile_id, self.profile.revision),
            provider_implementation_digest: self.profile.profile_id.clone(),
            backend_family: self.profile.backend_family.clone(),
            backend_build: None,
            transport: self.profile.transport,
            configuration_digest: None,
            engine_incarnation: self.profile.engine_incarnation.clone(),
            model_fingerprint: None,
            tokenizer_fingerprint: None,
            template_fingerprint: None,
            toolset_digest: None,
            operations,
            capacities: vec![
                CapacityEntry {
                    pool: crate::admission::CapacityPool::Compute,
                    unit: CapacityUnit::Requests,
                    value: None,
                    provenance: crate::admission::CapacityProvenance::Unknown,
                },
                // The Messages surface reports usage, not an engine KV pool, so
                // the residency capacity of this binding stays unknown instead
                // of being inferred from a context window.
                CapacityEntry {
                    pool: crate::admission::CapacityPool::ContextKv,
                    unit: CapacityUnit::Tokens,
                    value: None,
                    provenance: crate::admission::CapacityProvenance::Unknown,
                },
            ],
            raw_evidence: evidence,
        })
    }
}

#[cfg(test)]
pub(crate) fn merge_native_options(
    body: &mut serde_json::Value,
    options: &BTreeMap<String, serde_json::Value>,
    anthropic_2026_10_21: bool,
) -> Result<(), ProviderWireError> {
    crate::compat::wire::merge_native_options(body, options, anthropic_2026_10_21)
}

/// The rule violations of this binding, exposed for diagnostics.
pub fn rule_violations(
    messages: &[crate::request::InferenceMessage],
    api_version: &str,
) -> Vec<AnthropicRuleViolation> {
    match validate_messages(messages, api_version) {
        Ok(()) => Vec::new(),
        Err(violation) => vec![violation],
    }
}
