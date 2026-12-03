//! Open provider profiles and wire contracts.
//!
//! A profile is the non-secret, versioned description of one provider
//! binding: backend family, transport, endpoint origin, model, API version,
//! SDK closure, sampling capabilities, auth method, usage field mapping and
//! the physical resource domain it belongs to. The profile is sealed with the
//! request, so a recovered request keeps the exact interpretation of the
//! payload that was sent.
//!
//! Nothing here decides which model may be used. A profile describes one
//! actually configured binding; an unavailable capability stays `unknown` or
//! `unsupported` with its reason, and a missing catalog entry is not evidence
//! that a model does not exist.

use serde::{Deserialize, Serialize};

use shenko_types::object::Digest;

use crate::request::{ProviderBinding, TokenUsage};

/// Native extension namespaces kept distinct from the OpenAI-compatible
/// minimum common denominator.
pub const NATIVE_NAMESPACE_NINFER: &str = "native.ninfer";
pub const NATIVE_NAMESPACE_STRATA: &str = "native.strata";
pub const NATIVE_NAMESPACE_VLLM: &str = "native.vllm";
pub const NATIVE_NAMESPACE_ONE_CAT: &str = "native.1cat";

/// The backend family a binding actually speaks. `Other` keeps the set open
/// for an installed provider plugin that is not one of the four documented
/// native targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackendFamily {
    OpenAiCompatible,
    Anthropic,
    NInfer,
    Strata,
    Vllm,
    OneCat,
    Other(String),
}

impl BackendFamily {
    pub fn as_str(&self) -> &str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::Anthropic => "anthropic",
            Self::NInfer => "ninfer",
            Self::Strata => "strata",
            Self::Vllm => "vllm",
            Self::OneCat => "one_cat",
            Self::Other(name) => name,
        }
    }
}

/// How the bytes actually reach the backend. A profile never claims a
/// transport the deployment did not configure.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportKind {
    HttpJson,
    HttpSse,
    Grpc,
    Stdio,
    Sdk,
}

/// The actual credential method of one binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    /// API key in a dedicated header (`x-api-key`).
    ApiKeyHeader,
    /// `Authorization: Bearer <key>`; the default of newer SDK majors.
    Bearer,
    /// The endpoint needs no credential.
    None,
}

impl AuthMethod {
    pub fn header_name(&self) -> Option<&'static str> {
        match self {
            Self::ApiKeyHeader => Some("x-api-key"),
            Self::Bearer => Some("authorization"),
            Self::None => None,
        }
    }
}

/// Non-secret auth binding: the method, the header actually used and a digest
/// of the credential. The credential itself never enters a profile, a prompt,
/// a receipt or a log line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthBinding {
    pub method: AuthMethod,
    /// Header name actually sent. It is empty when no credential is used.
    pub header: String,
    /// blake3 hex of the exact credential bound to this profile. Two accounts
    /// on one endpoint are therefore two different bindings.
    #[serde(default)]
    pub credential_fingerprint: Option<String>,
}

impl AuthBinding {
    pub fn none() -> Self {
        Self { method: AuthMethod::None, header: String::new(), credential_fingerprint: None }
    }

    pub fn api_key_header(fingerprint: Option<String>) -> Self {
        Self {
            method: AuthMethod::ApiKeyHeader,
            header: "x-api-key".into(),
            credential_fingerprint: fingerprint,
        }
    }

    pub fn bearer(fingerprint: Option<String>) -> Self {
        Self {
            method: AuthMethod::Bearer,
            header: "authorization".into(),
            credential_fingerprint: fingerprint,
        }
    }
}

/// The SDK closure a binding actually uses. `direct_http` is a real choice:
/// the serializer records its own revision instead of omitting the contract.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SdkBinding {
    pub name: String,
    pub version: String,
    /// The auth method this SDK generation sends by default. The effective
    /// method is the profile's explicit auth binding; this records what the
    /// SDK would do on its own, so an upgrade that flips the default is
    /// visible instead of silently changing the wire.
    pub default_auth: AuthMethod,
}

/// Which sampling keys a binding accepts and which it forbids. A forbidden
/// key is omitted from the final wire entirely — `null`, `0` and an explicit
/// default are all values, not omissions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SamplingCapabilities {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forbidden: Vec<String>,
}

impl SamplingCapabilities {
    pub fn forbids(&self, key: &str) -> bool {
        self.forbidden.iter().any(|forbidden| forbidden == key)
    }

    pub fn allows(&self, key: &str) -> bool {
        self.allowed.iter().any(|allowed| allowed == key)
    }

    /// A binding that forbids a key it also allows is contradictory and is
    /// rejected at seal time rather than resolved at send time.
    pub fn is_consistent(&self) -> bool {
        !self.allowed.iter().any(|allowed| self.forbids(allowed))
    }
}

/// Where the backend reports its token counters. The paths are dotted JSON
/// paths into the raw response; a missing path stays unknown.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageFieldMapping {
    #[serde(default)]
    pub input_tokens_path: Option<String>,
    #[serde(default)]
    pub output_tokens_path: Option<String>,
    #[serde(default)]
    pub cache_read_tokens_path: Option<String>,
    #[serde(default)]
    pub cache_write_tokens_path: Option<String>,
}

/// The exact installed generation a process-backed provider binding executes.
///
/// A Code unit is selected, reimported and replaced independently of this
/// broker, so two installations can describe the same profile id, transport and
/// model while the executable bytes differ. This identity is part of the
/// profile and therefore of every profile comparison: a sealed request can only
/// be served by the exact generation (selection, descriptor, export and
/// executable) it was sealed against. It carries digests and portable ids only,
/// never a host path, a program override or a credential.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcessProviderIdentity {
    pub export_id: String,
    pub unit_id: String,
    pub revision: String,
    /// The Node process-load selection binding that captured these bytes.
    pub selection: Digest,
    /// The selected Code unit's own artifact (the `ProcessLoad` manifest).
    pub manifest: Digest,
    /// The exact retained `UnitDescriptor`, including its adapter config.
    pub descriptor: Digest,
    pub executable: Digest,
    /// The provider contract digest: unit, descriptor, selection, closure,
    /// declarations, export and owning descriptor document.
    pub contract: Digest,
    /// The stdio protocol major this generation was prepared for.
    pub protocol_major: u32,
}

impl ProcessProviderIdentity {
    pub fn validate(&self) -> anyhow::Result<()> {
        for (field, value) in [
            ("export id", &self.export_id),
            ("unit id", &self.unit_id),
            ("revision", &self.revision),
        ] {
            anyhow::ensure!(
                !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control),
                "process provider generation {field} is invalid"
            );
        }
        for (field, digest) in [
            ("selection", &self.selection),
            ("manifest", &self.manifest),
            ("descriptor", &self.descriptor),
            ("executable", &self.executable),
            ("contract", &self.contract),
        ] {
            anyhow::ensure!(
                digest.canonical_blake3_hex().is_some(),
                "process provider generation {field} digest is not canonical blake3"
            );
        }
        anyhow::ensure!(self.protocol_major >= 1, "process provider generation protocol major is invalid");
        Ok(())
    }
}

/// The complete non-secret wire contract of one provider binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderProfile {
    /// Stable identity of this profile revision, e.g. `native.vllm.chat_completions`.
    pub profile_id: String,
    /// Serializer/codec revision of this profile.
    pub revision: u32,
    pub backend_family: BackendFamily,
    pub transport: TransportKind,
    /// Scheme + host + port of the endpoint. Never carries credentials.
    pub endpoint_origin: String,
    pub model_id: String,
    /// Provider API version when the binding has one (`2026-10-21` for the
    /// current Claude Messages API). `None` means the binding does not carry
    /// an API version, not "unknown version".
    #[serde(default)]
    pub api_version: Option<String>,
    #[serde(default)]
    pub sdk: Option<SdkBinding>,
    pub request_schema_revision: u32,
    pub response_schema_revision: u32,
    #[serde(default)]
    pub gateway_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub beta_features: Vec<String>,
    #[serde(default)]
    pub sampling: SamplingCapabilities,
    #[serde(default = "AuthBinding::none")]
    pub auth: AuthBinding,
    #[serde(default)]
    pub usage: UsageFieldMapping,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub native_namespaces: Vec<String>,
    /// Identity of the physical engine/resource domain this binding shares.
    /// Two URLs that reach one resident engine must name one domain.
    pub resource_domain_id: String,
    #[serde(default)]
    pub engine_incarnation: Option<String>,
    #[serde(default = "default_max_tokens")]
    pub default_max_tokens: u64,
    #[serde(default)]
    pub serializer_revision: u32,
    /// Explicit local HTTP observation window, including for a declared compat profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_request_timeout_ms: Option<u64>,
    /// Present only for a binding executed by an installed Code provider
    /// process. It is compared with every other field of this profile, so two
    /// installations that share transport metadata cannot serve one another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub process_generation: Option<ProcessProviderIdentity>,
    /// Explicit API wire protocol family. When `None`, inferred from
    /// `backend_family` (`Anthropic` -> `AnthropicMessages`, all others ->
    /// `OpenAiCompletions`). Historical profiles omit this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_protocol: Option<crate::compat::ApiProtocol>,
    /// Explicit operator/plugin wire compatibility overrides modeled on `pi-ai`.
    /// Every override here carries `CompatProvenance::Declared` and never
    /// advertises probed backend capabilities (§13.6 / §13.7).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compat: Option<Box<crate::compat::ProviderCompat>>,
}

fn default_max_tokens() -> u64 {
    crate::request::DEFAULT_MAX_TOKENS
}

impl ProviderProfile {
    /// The sealed binding this profile produces.
    ///
    /// This convenience method names no prepared implementation. An adapter
    /// that executes an installed process unit retains its process identity and
    /// builds its binding with that unit's exact
    /// [`shenko_types::generation::SealedGenerationBinding`] instead.
    pub fn binding(&self) -> ProviderBinding {
        ProviderBinding::Profile { profile: self.clone(), prepared: None }
    }

    /// A new profile for another model on the same transport. It never edits
    /// an existing request seal or its endpoint.
    pub fn with_model(&self, model_id: &str) -> ProviderProfile {
        let mut profile = self.clone();
        profile.model_id = model_id.to_string();
        profile
    }

    /// Effective API wire protocol family of this profile.
    pub fn api_protocol(&self) -> crate::compat::ApiProtocol {
        crate::compat::ApiProtocol::from_profile(self)
    }

    /// Pin an explicit wire API protocol family on this profile.
    pub fn with_api_protocol(mut self, protocol: crate::compat::ApiProtocol) -> Self {
        self.api_protocol = Some(protocol);
        self
    }

    /// Attach explicit `pi-ai`-style compatibility overrides (`Declared`
    /// provenance) to this profile. Also aligns `api_protocol` when unset.
    pub fn with_compat(mut self, compat: crate::compat::ProviderCompat) -> Self {
        if self.api_protocol.is_none() {
            self.api_protocol = Some(compat.protocol());
        }
        self.compat = Some(Box::new(compat));
        self
    }

    /// Resolve effective wire compatibility settings with explicit per-field
    /// provenance (`Declared` over `HeuristicDefault`).
    pub fn resolved_compat(&self) -> crate::compat::ResolvedProviderCompat {
        crate::compat::resolve_provider_compat(self)
    }

    /// Identity comparison of two profiles. The credential fingerprint is part
    /// of it: two accounts on one endpoint are different bindings.
    pub fn matches(&self, other: &ProviderProfile) -> bool {
        self.model_id == other.model_id && self.matches_except_model(other)
    }

    /// Identity comparison that ignores the model. One runtime serves the
    /// models of its own transport; the sealed request still names the exact
    /// model that goes on the wire.
    pub fn matches_except_model(&self, other: &ProviderProfile) -> bool {
        self.profile_id == other.profile_id
            && self.revision == other.revision
            && self.backend_family == other.backend_family
            && self.transport == other.transport
            && self.endpoint_origin == other.endpoint_origin
            && self.api_version == other.api_version
            && self.sdk == other.sdk
            && self.request_schema_revision == other.request_schema_revision
            && self.response_schema_revision == other.response_schema_revision
            && self.gateway_profile == other.gateway_profile
            && self.beta_features == other.beta_features
            && self.sampling == other.sampling
            && self.auth == other.auth
            && self.usage == other.usage
            && self.native_namespaces == other.native_namespaces
            && self.resource_domain_id == other.resource_domain_id
            && self.engine_incarnation == other.engine_incarnation
            && self.default_max_tokens == other.default_max_tokens
            && self.serializer_revision == other.serializer_revision
            && self.local_request_timeout_ms == other.local_request_timeout_ms
            && self.process_generation == other.process_generation
            && self.api_protocol == other.api_protocol
            && self.compat == other.compat
    }

    /// The installed process generation this binding executes, when the
    /// binding is process-backed.
    pub fn process_generation(&self) -> Option<&ProcessProviderIdentity> {
        self.process_generation.as_ref()
    }

    /// Structural validation performed before a profile may be sealed.
    pub fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(!self.profile_id.trim().is_empty(), "provider profile id is empty");
        anyhow::ensure!(
            !self.model_id.trim().is_empty() && self.model_id.len() <= 512
                && !self.model_id.chars().any(char::is_control),
            "provider profile model id is invalid"
        );
        anyhow::ensure!(!self.resource_domain_id.trim().is_empty(), "provider profile has no resource domain");
        if self.process_generation.is_some() {
            self.validate_process_binding()?;
            return self.validate_seal_terms();
        }
        let url = reqwest::Url::parse(&self.endpoint_origin)
            .map_err(|_| anyhow::anyhow!("invalid provider endpoint origin"))?;
        anyhow::ensure!(
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "provider endpoint origin must be HTTP(S) without credentials/query/fragment"
        );
        self.validate_seal_terms()
    }

    /// The transport-independent terms every provider profile must satisfy.
    fn validate_seal_terms(&self) -> anyhow::Result<()> {
        anyhow::ensure!(self.sampling.is_consistent(), "provider sampling capabilities contradict themselves");
        if self.auth.method != AuthMethod::None {
            anyhow::ensure!(
                !self.auth.header.trim().is_empty()
                    && self.auth.header.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                    }),
                "provider auth header name is invalid"
            );
        }
        if let Some(compat) = &self.compat {
            let effective_protocol = self.api_protocol();
            anyhow::ensure!(
                compat.protocol() == effective_protocol,
                "provider compat protocol ({}) differs from profile api_protocol ({})",
                compat.protocol().as_str(),
                effective_protocol.as_str(),
            );
        }
        Ok(())
    }

    /// A process-backed binding has no HTTP origin: its endpoint identity is the
    /// exact installed generation, and this profile hands the child no
    /// credential. Only the real stdio computation profile validates here.
    fn validate_process_binding(&self) -> anyhow::Result<()> {
        let generation = self
            .process_generation
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("process provider validation without a generation"))?;
        generation.validate()?;
        anyhow::ensure!(
            self.transport == TransportKind::Stdio,
            "a process-backed provider binding is a stdio transport"
        );
        anyhow::ensure!(
            self.endpoint_origin.trim().is_empty(),
            "a process-backed provider binding has no HTTP endpoint origin; its identity is its generation"
        );
        anyhow::ensure!(
            self.sdk.is_none() && self.gateway_profile.is_none(),
            "a process-backed provider binding selects no SDK or gateway wire"
        );
        anyhow::ensure!(
            self.beta_features.is_empty(),
            "a process-backed provider binding declares no HTTP beta features"
        );
        Ok(())
    }

    /// The credential method actually used on the wire.
    pub fn effective_auth(&self) -> AuthMethod {
        match self.auth.method {
            AuthMethod::None => self.sdk.as_ref().map(|sdk| sdk.default_auth).unwrap_or(AuthMethod::None),
            method => method,
        }
    }

    /// Read the token counters this backend actually reported. A path that is
    /// absent, non-integer or negative stays unknown; an explicit zero is 0.
    pub fn read_usage(&self, raw: &serde_json::Value) -> TokenUsage {
        TokenUsage {
            input_tokens: read_counter(raw, self.usage.input_tokens_path.as_deref()),
            output_tokens: read_counter(raw, self.usage.output_tokens_path.as_deref()),
            cache_read_tokens: read_counter(raw, self.usage.cache_read_tokens_path.as_deref()),
            cache_write_tokens: read_counter(raw, self.usage.cache_write_tokens_path.as_deref()),
        }
    }

    /// The dotted JSON path of the input token counter of this binding.
    pub fn input_token_path(&self) -> Option<&str> {
        self.usage.input_tokens_path.as_deref()
    }

    /// Whether this binding may use a native extension namespace at all.
    pub fn declares_native(&self, namespace: &str) -> bool {
        self.native_namespaces.iter().any(|declared| declared == namespace)
    }
}

/// Read one dotted JSON path as a non-negative token counter.
fn read_counter(raw: &serde_json::Value, path: Option<&str>) -> Option<u64> {
    let path = path?;
    let mut current = raw;
    for segment in path.split('.') {
        current = current.get(segment)?;
    }
    current.as_u64()
}

/// The four documented native backend targets, each with the transport and
/// native namespace it actually uses. The endpoint, model and credential are
/// supplied by the deployment; the profile never invents them.
pub mod native_backends {
    use super::{
        AuthBinding, BackendFamily, ProviderProfile, SamplingCapabilities, TransportKind,
        UsageFieldMapping, NATIVE_NAMESPACE_NINFER, NATIVE_NAMESPACE_ONE_CAT,
        NATIVE_NAMESPACE_STRATA, NATIVE_NAMESPACE_VLLM,
    };

    fn base(
        profile_id: &str,
        family: BackendFamily,
        namespace: &str,
        endpoint_origin: &str,
        model_id: &str,
        resource_domain_id: &str,
        transport: TransportKind,
    ) -> ProviderProfile {
        ProviderProfile {
            profile_id: profile_id.to_string(),
            revision: 1,
            backend_family: family,
            transport,
            endpoint_origin: endpoint_origin.to_string(),
            model_id: model_id.to_string(),
            api_version: None,
            sdk: None,
            request_schema_revision: 1,
            response_schema_revision: 1,
            gateway_profile: None,
            beta_features: Vec::new(),
            sampling: SamplingCapabilities::default(),
            auth: AuthBinding::none(),
            usage: UsageFieldMapping::default(),
            native_namespaces: vec![namespace.to_string()],
            resource_domain_id: resource_domain_id.to_string(),
            engine_incarnation: None,
            default_max_tokens: super::default_max_tokens(),
            serializer_revision: 1,
            local_request_timeout_ms: None,
            process_generation: None,
            api_protocol: None,
            compat: None,
        }
    }

    /// NInfer: prefix reuse and engine-internal state retention. `prompt_cache_key`
    /// is a cache hint, not an engine session or slot handle.
    pub fn ninfer(
        endpoint_origin: &str,
        model_id: &str,
        resource_domain_id: &str,
    ) -> ProviderProfile {
        let mut profile = base(
            "native.ninfer.chat_completions",
            BackendFamily::NInfer,
            NATIVE_NAMESPACE_NINFER,
            endpoint_origin,
            model_id,
            resource_domain_id,
            TransportKind::HttpJson,
        );
        profile.usage = UsageFieldMapping {
            input_tokens_path: Some("usage.prompt_tokens".into()),
            output_tokens_path: Some("usage.completion_tokens".into()),
            cache_read_tokens_path: None,
            cache_write_tokens_path: None,
        };
        profile
    }

    /// Strata: host conversation parking and native engine events. Host parking
    /// is host RAM, not GPU residency.
    pub fn strata(
        endpoint_origin: &str,
        model_id: &str,
        resource_domain_id: &str,
    ) -> ProviderProfile {
        let mut profile = base(
            "native.strata.chat_completions",
            BackendFamily::Strata,
            NATIVE_NAMESPACE_STRATA,
            endpoint_origin,
            model_id,
            resource_domain_id,
            TransportKind::HttpJson,
        );
        profile.usage = UsageFieldMapping {
            input_tokens_path: Some("usage.prompt_tokens".into()),
            output_tokens_path: Some("usage.completion_tokens".into()),
            cache_read_tokens_path: None,
            cache_write_tokens_path: None,
        };
        profile
    }

    /// vLLM: prefix caching, cache salt and request/session identity. The
    /// Rust HTTP generate route of the pinned upstream commit does not carry
    /// `kv_hints`, so that operation is reported unsupported for this
    /// transport instead of being claimed.
    pub fn vllm(
        endpoint_origin: &str,
        model_id: &str,
        resource_domain_id: &str,
    ) -> ProviderProfile {
        let mut profile = base(
            "native.vllm.chat_completions",
            BackendFamily::Vllm,
            NATIVE_NAMESPACE_VLLM,
            endpoint_origin,
            model_id,
            resource_domain_id,
            TransportKind::HttpJson,
        );
        profile.usage = UsageFieldMapping {
            input_tokens_path: Some("usage.prompt_tokens".into()),
            output_tokens_path: Some("usage.completion_tokens".into()),
            cache_read_tokens_path: Some("usage.prompt_tokens_details.cached_tokens".into()),
            cache_write_tokens_path: None,
        };
        profile
    }

    /// 1Cat-vLLM: an independent fork. Unknown fields may be accepted and
    /// ignored, so an accepted request is never evidence that a native
    /// option took effect.
    pub fn one_cat(
        endpoint_origin: &str,
        model_id: &str,
        resource_domain_id: &str,
    ) -> ProviderProfile {
        let mut profile = base(
            "native.1cat.chat_completions",
            BackendFamily::OneCat,
            NATIVE_NAMESPACE_ONE_CAT,
            endpoint_origin,
            model_id,
            resource_domain_id,
            TransportKind::HttpJson,
        );
        profile.usage = UsageFieldMapping {
            input_tokens_path: Some("usage.prompt_tokens".into()),
            output_tokens_path: Some("usage.completion_tokens".into()),
            cache_read_tokens_path: None,
            cache_write_tokens_path: None,
        };
        profile
    }
}
