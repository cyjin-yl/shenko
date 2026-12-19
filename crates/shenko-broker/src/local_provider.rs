//! Local model provider — OpenAI-compatible /v1/chat/completions.
//!
//! Native local sampling options remain intact; Claude-only API restrictions
//! do not leak into this binding. The endpoint, model and credential are read
//! once at construction, and the sealed binding keeps the exact identity the
//! request was sent with.
use anyhow::{Context as _, Result, anyhow};
use tracing::{info, instrument};

use crate::anthropic_rules::ProviderCitation;
use crate::capability::{
    BackendCapabilitySnapshot, CacheSurfaces, DeclaredCapability, ProviderCapabilityDeclaration,
    QuotaSurfaces, probe_http_backend,
};
use crate::compat::{
    HttpTransport, OpenAiCompletionsCompat, ProviderAdapter, ProviderCompat, build_http_client,
    http_client_builder, resolve_declared_effort,
};
use crate::profile::{
    AuthBinding, AuthMethod, BackendFamily, ProviderProfile, SamplingCapabilities, TransportKind,
    UsageFieldMapping,
};
use crate::registry::{ProviderRuntime, TokenCount};
#[cfg(test)]
use crate::request::InferencePart;
use crate::request::{
    InferenceRequest, InferenceResponse, ProviderBinding, ProviderWireError,
};
use crate::stream::{BoundedStreamPublisher, StreamOutcome};

pub(crate) const DEFAULT_MODEL: &str = "qwen3.8-27b";
// Revisions 3 and 4 sealed total HTTP deadlines. New streams renew on output.
pub(crate) const SERIALIZER_REVISION: u32 = 5;

/// A configured OpenAI-compatible binding.
#[derive(Debug, Clone)]
pub struct LocalModelProvider {
    pub base_url: String,
    pub model: String,
    pub allow_invalid_certs: bool,
    profile: ProviderProfile,
    api_key: Option<String>,
}

impl LocalModelProvider {
    pub fn new(base_url: String, model: String) -> Self {
        let profile = local_profile(&base_url, &model, None, "unclassified.local");
        Self { base_url, model, allow_invalid_certs: false, profile, api_key: None }
    }

    /// Build from environment without embedding a private deployment endpoint.
    /// Later environment changes do not alter an existing or recovered binding.
    pub fn from_env() -> Result<Self> {
        let base_url = std::env::var("SHENKO_LOCAL_MODEL_URL").map_err(|_| {
            anyhow!("SHENKO_LOCAL_MODEL_URL is required when SHENKO_USE_LOCAL_MODEL=1")
        })?;
        let model =
            std::env::var("SHENKO_LOCAL_MODEL").unwrap_or_else(|_| DEFAULT_MODEL.to_string());
        anyhow::ensure!(!model.is_empty(), "SHENKO_LOCAL_MODEL must not be empty");
        let api_key = std::env::var("SHENKO_LOCAL_MODEL_API_KEY").ok().filter(|key| !key.is_empty());
        let profile = local_profile(
            &base_url,
            &model,
            api_key.as_ref().map(|key| credential_fingerprint(key)),
            "unclassified.local",
        );
        let provider = Self {
            base_url,
            model,
            allow_invalid_certs: std::env::var("SHENKO_LOCAL_INSECURE").as_deref() == Ok("1"),
            profile,
            api_key,
        };
        match std::env::var("SHENKO_LOCAL_MODEL_REQUEST_TIMEOUT_MS") {
            Ok(raw) => provider.with_request_timeout_ms(raw.parse()
                .context("SHENKO_LOCAL_MODEL_REQUEST_TIMEOUT_MS must be integer milliseconds")?),
            Err(std::env::VarError::NotPresent) => Ok(provider),
            Err(_) => Err(anyhow!("SHENKO_LOCAL_MODEL_REQUEST_TIMEOUT_MS must be valid UTF-8")),
        }
    }

    /// Configure a finite observation limit before requests are sealed. The
    /// one-day ceiling rejects accidental unbounded waits; zero never disables
    /// the limit. A timeout still leaves the provider outcome unknown.
    pub fn with_request_timeout_ms(mut self, timeout_ms: u64) -> Result<Self> {
        anyhow::ensure!((1..=86_400_000).contains(&timeout_ms),
            "local model request timeout must be 1..=86400000 milliseconds");
        self.profile.local_request_timeout_ms = Some(timeout_ms);
        Ok(self)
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

    /// Attach explicit `pi-ai`-style OpenAI-compatible wire settings
    /// (`Declared` provenance) to this binding. Sealing switches to the open
    /// `ProviderBinding::Profile` envelope so the exact compat contract is
    /// frozen into every request seal (§47.3).
    pub fn with_compat(mut self, compat: OpenAiCompletionsCompat) -> Self {
        self.profile = self
            .profile
            .with_compat(ProviderCompat::OpenAiCompletions(compat));
        self
    }

    /// The non-secret description of this binding.
    pub fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    /// The exact frozen binding this provider executes. Callers (broker or
    /// behavior evaluation) seal requests with it instead of rebuilding the
    /// non-secret envelope by hand.
    pub fn binding(&self) -> ProviderBinding {
        if self.profile.compat.is_some() || self.profile.api_protocol.is_some() {
            return self.profile.binding();
        }
        ProviderBinding::Local {
            base_url: self.base_url.clone(),
            model: self.model.clone(),
            allow_invalid_certs: self.allow_invalid_certs,
            serializer_revision: self.profile.serializer_revision,
            default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
            request_timeout_ms: self.profile.local_request_timeout_ms,
        }
    }

    fn validate_binding<'a>(&self, req: &'a InferenceRequest) -> Result<&'a ProviderBinding> {
        match &req.provider_binding {
            ProviderBinding::Local {
                base_url,
                model,
                allow_invalid_certs,
                serializer_revision,
                default_max_tokens,
                request_timeout_ms,
            } => {
                if self.profile.compat.is_some()
                    || self.profile.api_protocol.is_some()
                    || base_url != &self.base_url
                    || allow_invalid_certs != &self.allow_invalid_certs
                    || *serializer_revision != self.profile.serializer_revision
                    || *default_max_tokens != crate::request::DEFAULT_MAX_TOKENS
                    || request_timeout_ms != &self.profile.local_request_timeout_ms
                {
                    return Err(ProviderWireError::BindingMismatch.into());
                }
                // The model is the caller's choice on this transport; the sealed
                // request names the exact one that goes on the wire.
                let _ = model;
                Ok(&req.provider_binding)
            }
            ProviderBinding::Profile { profile, prepared } => {
                if prepared.is_some() || !self.profile.matches_except_model(profile) {
                    return Err(ProviderWireError::BindingMismatch.into());
                }
                Ok(&req.provider_binding)
            }
            _ => Err(ProviderWireError::BindingMismatch.into()),
        }
    }

    fn client(&self) -> Result<reqwest::Client> {
        let timeout_ms = self.profile.local_request_timeout_ms
            .unwrap_or(crate::request::DEFAULT_LOCAL_REQUEST_TIMEOUT_MS);
        build_http_client(timeout_ms, self.allow_invalid_certs)
    }

    #[instrument(skip(self, req))]
    pub async fn complete(&self, req: &InferenceRequest) -> Result<InferenceResponse> {
        self.validate_binding(req)?;
        let model = req.provider_binding.model();
        let adapter = ProviderAdapter::for_profile(&self.profile);
        let client = self.client()?;
        let transport = HttpTransport {
            client: &client,
            base_url: &self.base_url,
            api_key: self.api_key.as_deref(),
            provider_label: "local model API",
        };
        let parsed = adapter.execute_complete(&transport, &req.payload, model).await?;

        info!(
            model = %model,
            finish_reason = %parsed.response.stop_reason,
            in_tokens = ?parsed.response.usage.as_ref().and_then(|u| u.input_tokens),
            out_tokens = ?parsed.response.usage.as_ref().and_then(|u| u.output_tokens),
            "local inference complete"
        );

        Ok(parsed.response)
    }

    /// Stream one request from the provider's own event stream.
    pub async fn stream(
        &self,
        req: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
    ) -> Result<StreamOutcome> {
        self.validate_binding(req)?;
        let model = req.provider_binding.model();
        let adapter = ProviderAdapter::for_profile(&self.profile);
        let window = std::time::Duration::from_millis(self.profile.local_request_timeout_ms
            .unwrap_or(crate::request::DEFAULT_LOCAL_REQUEST_TIMEOUT_MS));
        let client = http_client_builder(window, self.allow_invalid_certs).build()?;
        let transport = HttpTransport {
            client: &client,
            base_url: &self.base_url,
            api_key: self.api_key.as_deref(),
            provider_label: "local model API",
        };
        adapter
            .execute_stream(&transport, &req.payload, model, publisher, Some(window))
            .await
    }
}

#[async_trait::async_trait]
impl ProviderRuntime for LocalModelProvider {
    fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    fn binding(&self) -> ProviderBinding {
        LocalModelProvider::binding(self)
    }

    fn declaration(&self) -> ProviderCapabilityDeclaration {
        // Facts of this implementation: it implements the OpenAI-compatible
        // SSE path and reads both the current and the older cache-hit usage
        // shapes. Its OpenAI surface owns no quota observation contract, so no
        // quota surface is declared even though an allowlisted header family
        // would be retained verbatim; that contract belongs to another
        // provider and is not borrowed from here.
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
            quota: QuotaSurfaces::UNDECLARED,
        }
    }

    fn resolve_effort(&self, requested: &str) -> Option<crate::effort::ProviderEffort> {
        resolve_declared_effort(&self.profile, requested)
    }

    async fn complete(&self, request: &InferenceRequest) -> Result<InferenceResponse> {
        LocalModelProvider::complete(self, request).await
    }

    async fn stream(
        &self,
        request: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
    ) -> Result<StreamOutcome> {
        LocalModelProvider::stream(self, request, publisher).await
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
        self.validate_binding(request)?;
        // The OpenAI-compatible surface has no token counting entry point. The
        // count stays unknown instead of being estimated from characters.
        Err(anyhow!("token counting is not available on this binding"))
    }

    async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
        self.probe_scope(crate::ProbeScope::Full).await
    }

    async fn idle_compute_evidence(&self, model: &str) -> Option<Vec<String>> {
        let client = self.client().ok()?;
        crate::capability::idle_compute_evidence(&client, &self.profile, &self.base_url, self.api_key.as_deref(), model).await
    }

    async fn probe_scope(&self, scope: crate::ProbeScope) -> Result<BackendCapabilitySnapshot> {
        let client = self.client()?;
        probe_http_backend(&client, &self.profile, &self.base_url, self.api_key.as_deref(), scope).await
    }
}

fn credential_fingerprint(api_key: &str) -> String {
    shenko_types::object::Digest::blake3(api_key.as_bytes()).0
}

/// The OpenAI-compatible profile of one configured binding.
fn local_profile(
    base_url: &str,
    model: &str,
    fingerprint: Option<String>,
    resource_domain_id: &str,
) -> ProviderProfile {
    ProviderProfile {
        profile_id: "local.openai.chat_completions".into(),
        revision: SERIALIZER_REVISION,
        backend_family: BackendFamily::OpenAiCompatible,
        transport: TransportKind::HttpJson,
        endpoint_origin: base_url.to_string(),
        model_id: model.to_string(),
        api_version: None,
        sdk: None,
        request_schema_revision: SERIALIZER_REVISION,
        response_schema_revision: SERIALIZER_REVISION,
        gateway_profile: None,
        beta_features: Vec::new(),
        sampling: SamplingCapabilities::default(),
        auth: AuthBinding {
            method: if fingerprint.is_some() { AuthMethod::ApiKeyHeader } else { AuthMethod::None },
            header: "x-api-key".into(),
            credential_fingerprint: fingerprint,
        },
        usage: UsageFieldMapping {
            input_tokens_path: Some("usage.prompt_tokens".into()),
            output_tokens_path: Some("usage.completion_tokens".into()),
            cache_read_tokens_path: Some("usage.prompt_tokens_details.cached_tokens".into()),
            cache_write_tokens_path: None,
        },
        native_namespaces: Vec::new(),
        resource_domain_id: resource_domain_id.to_string(),
        engine_incarnation: None,
        default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
        serializer_revision: SERIALIZER_REVISION,
        local_request_timeout_ms: Some(crate::request::DEFAULT_LOCAL_REQUEST_TIMEOUT_MS),
        process_generation: None,
        api_protocol: None,
        compat: None,
    }
}

/// Render message parts for an OpenAI-compatible surface. Delegates to the
/// unified `compat::wire` projection so local and native runtimes stay in sync.
#[cfg(test)]
pub(crate) fn openai_content(parts: &[InferencePart]) -> Result<serde_json::Value> {
    crate::compat::wire::openai_content(parts)
}

/// The citations a provider returned, kept verbatim.
pub type ResponseCitations = Vec<ProviderCitation>;
