//! Native backend runtimes — NInfer, Strata, vLLM and 1Cat-vLLM.
//!
//! The four native targets speak an OpenAI-compatible chat surface with their
//! own extensions. The runtime keeps their real differences: the native
//! namespaces a profile declares, the transport it actually uses, the usage
//! counters the backend reports and the diagnostics endpoint that family
//! exposes. A native extension is only claimed where the deployment showed
//! it; the profile's namespace name is not itself a guarantee.

use anyhow::{Result, anyhow};

use crate::capability::{
    BackendCapabilitySnapshot, CacheSurfaces, DeclaredCapability, ProviderCapabilityDeclaration,
    QuotaSurfaces, probe_http_backend,
};
use crate::compat::{
    HttpTransport, ProviderAdapter, ProviderCompat, build_http_client, resolve_declared_effort,
};
use crate::profile::ProviderProfile;
#[cfg(test)]
use crate::request::InferencePayload;
use crate::request::{InferenceRequest, InferenceResponse, ProviderBinding};
use crate::stream::{BoundedStreamPublisher, StreamOutcome};

/// One native backend binding.
#[derive(Debug, Clone)]
pub struct NativeBackendProvider {
    profile: ProviderProfile,
    api_key: Option<String>,
    allow_invalid_certs: bool,
}

impl NativeBackendProvider {
    pub fn new(profile: ProviderProfile, api_key: Option<String>) -> Result<Self> {
        profile.validate()?;
        Ok(Self { profile, api_key, allow_invalid_certs: false })
    }

    pub fn with_insecure_certs(mut self, allow: bool) -> Self {
        self.allow_invalid_certs = allow;
        self
    }

    /// Attach explicit `pi-ai`-style wire compatibility overrides (`Declared`
    /// provenance) to this native provider profile and re-validate.
    pub fn with_compat(mut self, compat: ProviderCompat) -> Result<Self> {
        self.profile = self.profile.with_compat(compat);
        self.profile.validate()?;
        Ok(self)
    }

    fn base_url(&self) -> String {
        self.profile.endpoint_origin.trim_end_matches('/').to_string()
    }

    fn client(&self) -> Result<reqwest::Client> {
        build_http_client(
            crate::request::DEFAULT_LOCAL_REQUEST_TIMEOUT_MS,
            self.allow_invalid_certs,
        )
    }

    /// Validate the sealed binding against this runtime's profile.
    fn validate_binding(&self, request: &InferenceRequest) -> Result<()> {
        let ProviderBinding::Profile { profile, prepared } = &request.provider_binding else {
            return Err(anyhow!("MODEL_PROVIDER_BINDING_MISMATCH: native runtime received a foreign binding"));
        };
        // This runtime executes a compiled-in transport profile. A binding that
        // names a prepared implementation generation belongs to that prepared
        // adapter; serving it here would run different bytes under identical
        // transport metadata.
        if prepared.is_some() {
            return Err(anyhow!(
                "MODEL_PROVIDER_BINDING_MISMATCH: the sealed binding names a prepared implementation generation"
            ));
        }
        if !self.profile.matches_except_model(profile) {
            return Err(anyhow!(
                "MODEL_PROVIDER_BINDING_MISMATCH: the sealed profile differs from the installed runtime"
            ));
        }
        Ok(())
    }

    /// The body of one chat request. Native options are preserved verbatim:
    /// an unknown native field is passed on, and whether the backend honoured
    /// it is a fact the capability snapshot records separately. The envelope
    /// fields are not native options, so a sealed option cannot rewrite the
    /// model, the messages, the output reservation or the transport: it is an
    /// explicit error instead of a silent re-interpretation of the seal.
    #[cfg(test)]
    fn body(
        &self,
        payload: &InferencePayload,
        model: &str,
        stream: bool,
    ) -> Result<serde_json::Value> {
        let adapter = ProviderAdapter::for_profile(&self.profile);
        Ok(adapter.project_request(payload, model, stream)?.body)
    }
}

#[async_trait::async_trait]
impl crate::registry::ProviderRuntime for NativeBackendProvider {
    fn profile(&self) -> &ProviderProfile {
        &self.profile
    }

    fn binding(&self) -> ProviderBinding {
        self.profile.binding()
    }

    fn resolve_effort(&self, requested: &str) -> Option<crate::effort::ProviderEffort> {
        resolve_declared_effort(&self.profile, requested)
    }

    fn declaration(&self) -> ProviderCapabilityDeclaration {
        // Facts of this implementation: it sends the OpenAI-compatible
        // streaming request and parses the provider's own SSE frames, and it
        // reads whatever usage counters the sealed profile maps. The profile's
        // native namespace is not a cache declaration, and none of the four
        // families owns a quota observation contract on this surface.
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

    async fn complete(&self, request: &InferenceRequest) -> Result<InferenceResponse> {
        self.validate_binding(request)?;
        let model = request.provider_binding.model();
        let adapter = ProviderAdapter::for_profile(&self.profile);
        let client = self.client()?;
        let base_url = self.base_url();
        let transport = HttpTransport {
            client: &client,
            base_url: &base_url,
            api_key: self.api_key.as_deref(),
            provider_label: "native backend",
        };
        let parsed = adapter
            .execute_complete(&transport, &request.payload, model)
            .await?;
        Ok(parsed.response)
    }

    async fn stream(
        &self,
        request: &InferenceRequest,
        publisher: &BoundedStreamPublisher,
    ) -> Result<StreamOutcome> {
        self.validate_binding(request)?;
        let model = request.provider_binding.model();
        let adapter = ProviderAdapter::for_profile(&self.profile);
        let client = self.client()?;
        let base_url = self.base_url();
        let transport = HttpTransport {
            client: &client,
            base_url: &base_url,
            api_key: self.api_key.as_deref(),
            provider_label: "native backend",
        };
        adapter
            .execute_stream(&transport, &request.payload, model, publisher, None)
            .await
    }

    async fn count_tokens(&self, request: &InferenceRequest) -> Result<crate::registry::TokenCount> {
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
        let base_url = self.base_url();
        crate::capability::idle_compute_evidence(
            &client,
            &self.profile,
            &base_url,
            self.api_key.as_deref(),
            model,
        )
        .await
    }

    async fn probe_scope(&self, scope: crate::ProbeScope) -> Result<BackendCapabilitySnapshot> {
        let client = self.client()?;
        let base_url = self.base_url();
        probe_http_backend(&client, &self.profile, &base_url, self.api_key.as_deref(), scope).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::request::{InferenceMessage, ProviderWireError};
    use std::collections::BTreeMap;

    fn provider() -> NativeBackendProvider {
        NativeBackendProvider::new(
            crate::profile::native_backends::vllm(
                "http://127.0.0.1:8000",
                "fixture-model",
                "fixture-domain",
            ),
            None,
        )
        .expect("a native vLLM profile is constructible")
    }

    fn payload(native_options: BTreeMap<String, serde_json::Value>) -> InferencePayload {
        InferencePayload {
            system_prompt: "system".into(),
            messages: vec![InferenceMessage::text("user", "hello")],
            max_tokens: Some(64),
            tools: Vec::new(),
            native_options,
        }
    }

    fn one(key: &str, value: serde_json::Value) -> BTreeMap<String, serde_json::Value> {
        BTreeMap::from([(key.to_string(), value)])
    }

    /// The sealed envelope is not a native-option namespace. A payload that
    /// named `model` would otherwise rewrite the wire model while the seal and
    /// the effective inference still reported the frozen one.
    #[test]
    fn a_sealed_native_option_cannot_rewrite_the_envelope() {
        let provider = provider();
        for reserved in ["model", "messages", "max_tokens", "stream"] {
            let payload = payload(one(reserved, serde_json::json!("rewritten")));
            let error = provider
                .body(&payload, "fixture-model", false)
                .expect_err("an envelope field is not a native option");
            let wire = error
                .downcast_ref::<ProviderWireError>()
                .expect("the rejection is a typed wire error");
            assert!(
                matches!(wire, ProviderWireError::ReservedOption(key) if key.as_str() == reserved),
                "{reserved} must be rejected as an envelope field"
            );
        }
    }

    /// A residency option the sealer named travels verbatim on both the
    /// blocking and the streaming wire; the runtime never rewrites it, so the
    /// affinity that was sealed is the affinity the backend receives.
    #[test]
    fn a_sealed_residency_option_reaches_the_wire_verbatim() {
        let provider = provider();
        let payload = payload(BTreeMap::from([
            ("cache_salt".to_string(), serde_json::json!("context-7")),
            (
                "kv_transfer_params".to_string(),
                serde_json::json!({ "do_remote_decode": false }),
            ),
        ]));
        let blocking = provider
            .body(&payload, "fixture-model", false)
            .expect("a residency option is passed through");
        assert_eq!(blocking["cache_salt"], serde_json::json!("context-7"));
        assert_eq!(
            blocking["kv_transfer_params"],
            serde_json::json!({ "do_remote_decode": false })
        );
        assert_eq!(blocking["model"], serde_json::json!("fixture-model"));
        assert_eq!(blocking["max_tokens"], serde_json::json!(64));
        assert!(blocking.get("stream").is_none());

        let streaming = provider
            .body(&payload, "fixture-model", true)
            .expect("a residency option is passed through on the stream surface");
        assert_eq!(streaming["cache_salt"], serde_json::json!("context-7"));
        assert_eq!(streaming["stream"], serde_json::json!(true));
        assert_eq!(
            streaming["stream_options"],
            serde_json::json!({ "include_usage": true })
        );
    }

    /// Rich text must survive the native selector with or without an image.
    /// The same expected projections bind the shared local renderer and both
    /// native request modes without contacting any backend.
    #[test]
    fn rich_parts_survive_with_and_without_images() {
        use crate::request::InferencePart;
        use serde_json::json;
        use std::sync::Arc;

        let provider = provider();
        let mut payload = payload(BTreeMap::new());
        let parts = vec![
            InferencePart::text("before\n"),
            InferencePart::Document {
                source: "document-source".into(),
                media_type: Some("text/plain".into()),
                title: Some("Document title".into()),
                citations_enabled: true,
            },
            InferencePart::text("\nbetween\n"),
            InferencePart::Citation {
                text: "citation text".into(),
                cited_text: "cited passage".into(),
                document_index: Some(0),
                document_title: Some("Document title".into()),
            },
            InferencePart::SearchResult {
                source: "search-source".into(),
                title: Some("Search title".into()),
                content: "search body".into(),
                citations_enabled: true,
            },
            InferencePart::text("\nafter"),
        ];
        let expected_text = concat!(
            "before\n[document text/plain] Document title (document-source)",
            "\nbetween\ncitation text[search-source] Search title\nsearch body\nafter",
        );
        let expected_blocks = json!([
            {"type": "text", "text": "before\n"},
            {"type": "text", "text": "[document text/plain] Document title (document-source)"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AQID"}},
            {"type": "text", "text": "\nbetween\n"},
            {"type": "text", "text": "citation text"},
            {"type": "text", "text": "[search-source] Search title\nsearch body"},
            {"type": "text", "text": "\nafter"},
        ]);
        for with_image in [false, true] {
            payload.messages[0].parts = parts.clone();
            if with_image {
                payload.messages[0].parts.insert(
                    2,
                    InferencePart::image("image/png", Arc::from([1u8, 2, 3])),
                );
            }
            let expected = if with_image { expected_blocks.clone() } else { json!(expected_text) };
            assert_eq!(
                crate::local_provider::openai_content(&payload.messages[0].parts).unwrap(),
                expected,
            );
            for stream in [false, true] {
                let body = provider.body(&payload, "fixture-model", stream).unwrap();
                assert_eq!(body["messages"][1]["content"], expected);
                assert_eq!(body["messages"][0], json!({"role": "system", "content": "system"}));
                assert_eq!(body["messages"][1]["role"], "user");
            }
        }
        assert_eq!(crate::local_provider::openai_content(&[]).unwrap(), json!(""));
        assert_eq!(
            crate::local_provider::openai_content(&[
                InferencePart::text("plain "), InferencePart::text("text\n"),
            ]).unwrap(),
            json!("plain text\n"),
        );
        for (media_type, bytes) in [("image/png", vec![]), ("text/plain", vec![1])] {
            payload.messages[0].parts = vec![
                InferencePart::text("before"),
                InferencePart::image(media_type, Arc::from(bytes)),
            ];
            assert!(crate::local_provider::openai_content(&payload.messages[0].parts).is_err());
            for stream in [false, true] {
                assert!(provider.body(&payload, "fixture-model", stream).is_err());
            }
        }
    }
}
