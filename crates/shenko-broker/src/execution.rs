//! The execution of one admitted request.
//!
//! The dispatch fence is checked at the send boundary, the provider runtime
//! is resolved from the sealed binding, and the terminal result is produced
//! from what the provider actually reported. A fenced request provably never
//! left; an unknown outcome keeps its capacity and stays recoverable.

use std::{panic::AssertUnwindSafe, sync::Arc};

use futures::FutureExt as _;
use tracing::warn;

use crate::capability::{CapabilityRequirement, CapabilityVerdict, ProviderCapabilityDeclaration};
use crate::kv::{KvAllocator, LeaseDemand, LeaseSide, ReportedKvUsage, ResidencyIdentity};
use crate::registry::{ProviderRegistry, ProviderRuntime};
use crate::request::{
    EffectiveInference, InferenceRequest, InferenceResponse, InferenceResult, InferenceStatus,
    ProviderRejection, ProviderWireError, RequestPurpose, StreamEvidence,
    TerminationEvidence, TerminationKind,
};
use crate::resource::ResourceDomain;
use crate::stream::{BoundedStreamPublisher, StreamSinkError};

use crate::broker::{DispatchFence, InferenceReceiptSink, StreamSubmission};

/// The residency context one request executes against.
///
/// It is the conversation the request belongs to, so successive turns of one
/// window renew the same lease and a different window never inherits it.
fn residency_context(request: &InferenceRequest) -> String {
    request.conversation_id.to_string()
}

/// The original worker-owned services for one admitted execution. This only
/// borrows the installed runtime and physical accounting owners; it creates no
/// provider, capacity pool, cancellation lifetime or replacement receipt.
#[derive(Clone, Copy)]
pub(crate) struct ExecutionContext<'a> {
    pub(crate) registry: &'a Arc<ProviderRegistry>,
    pub(crate) domain: &'a Arc<ResourceDomain>,
    pub(crate) kv: &'a Arc<KvAllocator>,
    pub(crate) error_sink: &'a crate::error_sink::ErrorSinkCell,
    pub(crate) stop: &'a tokio_util::sync::CancellationToken,
}

/// Execute one admitted request and produce its terminal result.
///
/// The result carries whether execution attempted to report a specific cause
/// such as a sealed HTTP deadline or provider rejection. Completion avoids a
/// second generic diagnostic for the same cause. This flag is not a durable
/// write acknowledgement: SPEC 45.14 keeps journal failure fail-soft and
/// observable through dropped counters. E1 and settlement remain separate.
pub(crate) async fn execute_request(
    request: &InferenceRequest,
    receipt_sink: Option<&Arc<dyn InferenceReceiptSink>>,
    purpose: RequestPurpose,
    stream: Option<StreamSubmission>,
    context: &ExecutionContext<'_>,
) -> ExecutedRequest {
    let ExecutionContext { domain, kv, .. } = *context;
    // A running request is a real reader of its context's residency. While it
    // runs the context is not an eviction candidate, and a release requested in
    // the meantime stays pending until this read ends (step 6). A first
    // request for a context has no lease yet, so there is nothing to hold.
    let context_id = residency_context(request);
    let reading = {
        let mut pool = domain.kv_mut();
        kv.begin_read(&mut pool, &context_id).is_ok()
    };
    let (result, cause_report_attempted) = execute_admitted(
        request,
        receipt_sink,
        purpose,
        stream,
        context,
    )
    .await;
    if reading {
        let mut pool = domain.kv_mut();
        if result.termination.kind == TerminationKind::Unknown {
            // The backend may still be reading this context: a dropped
            // connection, a deadline or an unknown dispatch fence is not proof
            // that it stopped. The read hold stays charged and off the
            // eviction list until the original terminal evidence arrives and
            // the reconciliation path drains it (step 6).
            kv.hold_unknown_read(&mut pool, &request.request_id.to_string(), &context_id);
        } else {
            let _ = kv.end_read(&mut pool, &context_id);
        }
    }
    ExecutedRequest { result, cause_report_attempted }
}

/// One executed request and whether cause reporting was attempted.
pub(crate) struct ExecutedRequest {
    /// The terminal result of this request.
    pub result: InferenceResult,
    /// Whether a specific cause was submitted to the fail-soft reporter.
    pub cause_report_attempted: bool,
}

/// Dispatch one admitted request and settle its terminal result.
async fn execute_admitted(
    request: &InferenceRequest,
    receipt_sink: Option<&Arc<dyn InferenceReceiptSink>>,
    purpose: RequestPurpose,
    stream: Option<StreamSubmission>,
    context: &ExecutionContext<'_>,
) -> (InferenceResult, bool) {
    let ExecutionContext { registry, error_sink, stop, .. } = *context;
    if stop.is_cancelled() {
        return (stopped_before_dispatch(request, purpose), false);
    }
    let admitted = receipt_sink.map_or(Ok(DispatchFence::Send), |sink| sink.may_dispatch());
    match admitted {
        Ok(DispatchFence::Send) => {
            let Some(runtime) = registry.runtime_for(&request.provider_binding) else {
                crate::error_sink::journal_runtime_error(
                    error_sink,
                    &crate::error_sink::report_for(
                        request,
                        purpose,
                        "INFERENCE_PROVIDER_UNAVAILABLE",
                        "no installed provider runtime can serve this binding",
                    ),
                );
                return (
                    failure_result(
                        request,
                        purpose,
                        &anyhow::Error::new(LocalDispatchError::NoProviderRuntime),
                        None,
                    ),
                    true,
                );
            };
            if !runtime.available() {
                return (unavailable_before_dispatch(request, purpose), false);
            }
            // A surface this binding declared it cannot serve is not attempted.
            // The request settles as provably never dispatched instead of
            // becoming an unknown remote outcome. The declaration is the only
            // claim: a surface that was never declared is not refused here,
            // because refusing it would assert an unproved "unsupported".
            if stream.is_some() {
                let declaration = ProviderCapabilityDeclaration::with_observation(
                    &runtime.declaration(),
                    &context.domain.probed_capability_declaration(),
                );
                if let CapabilityVerdict::Refused { code, reason } =
                    declaration.verdict(CapabilityRequirement::Streaming)
                {
                    crate::error_sink::journal_runtime_error(
                        error_sink,
                        &crate::error_sink::report_for(request, purpose, code, &reason),
                    );
                    return (unavailable_before_dispatch(request, purpose), true);
                }
            }
            match stream {
                Some(stream) => execute_stream(request, purpose, runtime, stream, context).await,
                None => execute_complete(request, purpose, runtime, context).await,
            }
        }
        otherwise => {
            let mut cause_report_attempted = false;
            let status = match otherwise {
                Ok(DispatchFence::Fenced) => InferenceStatus::Cancelled,
                Err(error) => {
                    warn!(request_id=%request.request_id, %error, "model dispatch fence could not be checked");
                    crate::error_sink::journal_runtime_error(
                        error_sink,
                        &crate::error_sink::report_for(
                            request,
                            purpose,
                            "INFERENCE_FENCE_UNCHECKED",
                            "the dispatch fence could not be checked; the request stays recoverable",
                        ),
                    );
                    // The unchecked fence was submitted to the fail-soft
                    // reporter. Completion must still retain Unknown even
                    // though it avoids a second generic diagnostic.
                    cause_report_attempted = true;
                    InferenceStatus::Failed
                }
                Ok(DispatchFence::Unknown) => InferenceStatus::Failed,
                Ok(DispatchFence::Send) => unreachable!("dispatched above"),
            };
            // A fenced request provably never sent; an unknown verdict means a
            // dispatch may already exist, so its terminal evidence stays
            // recoverable instead of a false never-sent claim.
            let termination = if status == InferenceStatus::Cancelled {
                TerminationEvidence::never_dispatched()
            } else {
                TerminationEvidence::unknown()
            };
            (
                InferenceResult {
                    request_id: request.request_id,
                    status,
                    response: None,
                    effective: EffectiveInference::for_request(request),
                    termination,
                    purpose,
                    stream: None,
                    quota_headers: Vec::new(),
                },
                cause_report_attempted,
            )
        }
    }
}

/// Run one complete request.
async fn execute_complete(
    request: &InferenceRequest,
    purpose: RequestPurpose,
    runtime: Arc<dyn ProviderRuntime>,
    context: &ExecutionContext<'_>,
) -> (InferenceResult, bool) {
    let ExecutionContext { domain, kv, error_sink, stop, .. } = *context;
    match provider_outcome(async { runtime.complete_cancellable(request, stop).await }).await {
        Ok(response) => {
            let terminal = terminal_stop_reason(&runtime, &response.stop_reason);
            let termination = termination_evidence(&response, terminal,
                request.payload.max_tokens.unwrap_or_else(|| request.provider_binding.default_max_tokens()));
            observe_kv(domain, kv, request, purpose, response.usage.as_ref());
            let quota_headers = response.ratelimit_headers.clone();
            (
                InferenceResult {
                    request_id: request.request_id,
                    status: if terminal { InferenceStatus::Success } else { InferenceStatus::Failed },
                    response: Some(response),
                    effective: EffectiveInference::for_request(request),
                    termination,
                    purpose,
                    stream: None,
                    quota_headers,
                },
                // The provider answered. Nothing failed, so no cause was
                // recorded; a non-terminal answer leaves the unknown outcome
                // for the broker's completion path to state.
                false,
            )
        }
        Err(error) => {
            let cause_report_attempted = journal_provider_error(request, purpose, &error, error_sink);
            (
                failure_result(request, purpose, &error, None),
                // This records only the attempt to report the transport cause.
                cause_report_attempted,
            )
        }
    }
}

/// Run one streamed request.
///
/// The stream starts at the provider. The durable journal receives the
/// ordered batches and the terminal unit; the public surface receives the
/// gated text. Both happen independently of the caller: a subject that
/// disappears does not remove the evidence.
async fn execute_stream(
    request: &InferenceRequest,
    purpose: RequestPurpose,
    runtime: Arc<dyn ProviderRuntime>,
    stream: StreamSubmission,
    context: &ExecutionContext<'_>,
) -> (InferenceResult, bool) {
    let ExecutionContext { domain, kv, error_sink, stop, .. } = *context;
    let publisher = BoundedStreamPublisher::new(
        request.request_id,
        stream.identity,
        stream.journal,
        stream.public,
    );
    let journaled = publisher.has_journal();
    if let Err(error) = publisher.open(&request.provider_binding, now_ms()) {
        return (
            failure_result(
                request,
                purpose,
                &anyhow::Error::new(LocalDispatchError::JournalOpenFailed(error)),
                None,
            ),
            false,
        );
    }
    let outcome = provider_outcome(async {
        runtime.stream_cancellable(request, &publisher, stop).await
    }).await;
    let (response, termination, status, events, batches, quota_headers, cause_report_attempted) = match outcome {
        Ok(outcome) => {
            let terminal = terminal_stop_reason(&runtime, &outcome.response.stop_reason);
            let termination = termination_evidence(&outcome.response, terminal,
                request.payload.max_tokens.unwrap_or_else(|| request.provider_binding.default_max_tokens()));
            let status = if terminal { InferenceStatus::Success } else { InferenceStatus::Failed };
            let quota_headers = outcome.response.ratelimit_headers.clone();
            (
                Some(outcome.response),
                termination,
                status,
                outcome.events,
                outcome.batches,
                quota_headers,
                false,
            )
        }
        Err(error) => {
            let cause_report_attempted = journal_provider_error(request, purpose, &error, error_sink);
            // Streaming and complete calls classify the same transport facts.
            // In particular a deadline is still unknown, while an explicit
            // provider rejection is not lost behind a generic stream error.
            let failed = failure_result(request, purpose, &error, None);
            // Reporting is fail-soft; E1 remains the authority on termination.
            (None, failed.termination, failed.status, 0, 0, failed.quota_headers, cause_report_attempted)
        }
    };
    // The terminal receipt is written here, independently of the caller.
    let _ = publisher.finish(&termination, now_ms());
    let public_chunks = publisher.published_chunks();
    if let Some(response) = &response {
        observe_kv(domain, kv, request, purpose, response.usage.as_ref());
    }
    (
        InferenceResult {
            request_id: request.request_id,
            status,
            response,
            effective: EffectiveInference::for_request(request),
            termination,
            purpose,
            stream: Some(StreamEvidence { events, batches, public_chunks, journaled }),
            quota_headers,
        },
        cause_report_attempted,
    )
}

/// Report the transport fact without copying credentials, URL query values or
/// provider response text into the error journal. A timeout explains why the
/// local reader ended; it is never a provider cancellation acknowledgement.
///
/// The report names the cause and, for a deadline, the sealed observation
/// limit. Returning true records the reporting attempt, including when there
/// is no sink or its fail-soft write fails; it never confirms persistence.
/// The original result/stream terminal and retained debt stay independent.
fn journal_provider_error(
    request: &InferenceRequest,
    purpose: RequestPurpose,
    error: &anyhow::Error,
    error_sink: &crate::error_sink::ErrorSinkCell,
) -> bool {
    let (code, message) = if error.is::<ProviderPanicked>() {
        ("INFERENCE_PROVIDER_PANICKED", "the owned provider future unwound before a conclusive result; the original request remains Unknown and its capacity stays charged".into())
    } else if error.is::<LocalObservationStopped>() {
        ("INFERENCE_OBSERVATION_STOPPED", "runtime shutdown closed the local provider observation; remote termination is unconfirmed and the original request remains Unknown".into())
    } else if let Some(idle) = error.downcast_ref::<crate::compat::StreamIdleTimeout>() {
        ("INFERENCE_TRANSPORT_TIMEOUT", format!("{idle}; remote termination is unconfirmed and the original request must be reconciled"))
    } else if never_connected(error) {
        ("INFERENCE_PROVIDER_UNAVAILABLE", "the provider could not be reached; the request was never sent".into())
    } else if error.downcast_ref::<reqwest::Error>().is_some_and(|error| error.is_timeout()) {
        let limit = request.provider_binding.local_request_timeout_ms()
            .map(|milliseconds| format!(" after the sealed {milliseconds} ms observation limit"))
            .unwrap_or_default();
        ("INFERENCE_TRANSPORT_TIMEOUT", format!(
            "provider HTTP request timed out{limit}; remote termination is unconfirmed and the original request must be reconciled"
        ))
    } else if let Some(rejection) = error.downcast_ref::<ProviderRejection>() {
        let excerpt = rejection
            .raw_body
            .as_deref()
            .map(|body| sanitize_error_excerpt(body, 400))
            .filter(|text| !text.is_empty());
        let detail = match excerpt {
            Some(excerpt) => format!(
                "provider rejected the request with HTTP {}: {excerpt}",
                rejection.http_status
            ),
            None => format!("provider rejected the request with HTTP {}", rejection.http_status),
        };
        ("INFERENCE_PROVIDER_REJECTED", detail)
    } else if let Some(http_err) = error.downcast_ref::<crate::compat::ProviderHttpError>() {
        // Keep status/provider visible without copying raw_body into RuntimeErrorSink.
        ("INFERENCE_PROVIDER_FAILED", http_err.to_string())
    } else if let Some(req_err) = error.downcast_ref::<reqwest::Error>() {
        let summary = sanitize_error_excerpt(&req_err.to_string(), 400);
        (
            "INFERENCE_PROVIDER_FAILED",
            format!(
                "provider transport error ({summary}); remote outcome unknown, reconcile the original request"
            ),
        )
    } else if let Some(wire) = error.downcast_ref::<ProviderWireError>() {
        (wire.code().as_str(), "sealed provider request failed local wire validation".to_string())
    } else {
        ("INFERENCE_PROVIDER_FAILED", "provider request failed without conclusive terminal evidence; reconcile the original request".to_string())
    };
    warn!(request_id=%request.request_id, code, detail=%message, "provider request did not complete");
    crate::error_sink::journal_runtime_error(
        error_sink,
        &crate::error_sink::report_for(request, purpose, code, &message),
    );
    true
}

/// Produce a single-line, secret-scrubbed, char-bounded excerpt suitable for
/// `RuntimeErrorSink` without leaking credentials, bearer tokens, or URL queries.
fn sanitize_error_excerpt(raw: &str, max_chars: usize) -> String {
    let mut collapsed = String::with_capacity(raw.len().min(max_chars.saturating_mul(2)));
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() || ch.is_control() {
            if !prev_space {
                collapsed.push(' ');
                prev_space = true;
            }
        } else {
            collapsed.push(ch);
            prev_space = false;
        }
    }
    let trimmed = collapsed.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return String::new();
    }
    let mut scrubbed = String::with_capacity(trimmed.len());
    for (idx, token) in trimmed.split(' ').enumerate() {
        if idx > 0 {
            scrubbed.push(' ');
        }
        scrubbed.push_str(&scrub_token(token));
    }
    // Redact `Bearer <secret>` pairs across adjacent tokens.
    let mut final_words: Vec<String> = Vec::new();
    let mut redact_next = false;
    for word in scrubbed.split(' ') {
        if redact_next {
            final_words.push("[redacted]".into());
            redact_next = false;
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower == "authorization:" || lower == "x-api-key:" {
            final_words.push(word.into());
            redact_next = true;
        } else {
            final_words.push(word.into());
        }
    }
    let joined = final_words.join(" ");
    let mut chars = joined.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

fn scrub_token(token: &str) -> String {
    // Strip URL userinfo (`://user:pass@host`) and query strings (`?foo=bar`).
    if let Some(scheme_pos) = token.find("://") {
        let mut s = token.to_string();
        if let Some(q_pos) = s.find('?') {
            let suffix_end = s[q_pos..]
                .find([')', ']', '"', '\'', ',', ';'])
                .map(|off| q_pos + off)
                .unwrap_or(s.len());
            s.replace_range(q_pos..suffix_end, "?[redacted]");
        }
        let after_scheme = scheme_pos + 3;
        let auth_end = s[after_scheme..]
            .find('/')
            .map(|off| after_scheme + off)
            .unwrap_or(s.len());
        if let Some(at_rel) = s[after_scheme..auth_end].rfind('@') {
            s.replace_range(after_scheme..after_scheme + at_rel, "[redacted]");
        }
        return s;
    }
    let lower = token.to_ascii_lowercase();
    if lower.starts_with("sk-") || lower.starts_with("\"sk-") {
        return "[redacted]".into();
    }
    for prefix in ["api_key=", "apikey=", "token=", "secret=", "password=", "key="] {
        if let Some(pos) = lower.find(prefix) {
            let value_start = pos + prefix.len();
            return format!("{}[redacted]", &token[..value_start]);
        }
    }
    token.to_string()
}

/// The owned HTTP future ended locally. This is deliberately not a
/// LocalDispatchError: a dispatched remote generation remains Unknown.
#[derive(Debug, thiserror::Error)]
#[error("local inference observation stopped; remote completion is unknown")]
pub(crate) struct LocalObservationStopped;

/// Catch only the plugin's execution future. Dispatch fences, durable sink
/// writes and the broker's settlement machinery keep their own error paths;
/// a panic there must not be reclassified as an ordinary provider failure.
/// The plugin's future has actually unwound before this returns. Its contract
/// still forbids leaking independently spawned workers behind that future.
async fn provider_outcome<T>(future: impl std::future::Future<Output = anyhow::Result<T>>)
    -> anyhow::Result<T>
{
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(outcome) => outcome,
        // A plugin panic payload can contain request text or credentials.
        // Retain a typed cause, never copy its arbitrary payload into E1.
        Err(_) => Err(ProviderPanicked.into()),
    }
}

#[derive(Debug, thiserror::Error)]
#[error("owned provider future panicked; original request outcome remains unknown")]
struct ProviderPanicked;

pub(crate) fn stopped_before_dispatch(request: &InferenceRequest, purpose: RequestPurpose)
    -> InferenceResult
{
    InferenceResult {
        request_id: request.request_id, status: InferenceStatus::Cancelled,
        response: None, effective: EffectiveInference::for_request(request),
        termination: TerminationEvidence::never_dispatched(), purpose,
        stream: None, quota_headers: Vec::new(),
    }
}

/// The terminal result of a request the binding provably never left. It is
/// `Unavailable` rather than `Failed` because no remote outcome could have
/// happened, and `never_dispatched` keeps it out of the unknown debt.
fn unavailable_before_dispatch(
    request: &InferenceRequest,
    purpose: RequestPurpose,
) -> InferenceResult {
    InferenceResult {
        request_id: request.request_id,
        status: InferenceStatus::Unavailable,
        response: None,
        effective: EffectiveInference::for_request(request),
        termination: TerminationEvidence::never_dispatched(),
        purpose,
        stream: None,
        quota_headers: Vec::new(),
    }
}

/// Whether the provider's stop reason is a real terminal outcome.
pub(crate) fn terminal_stop_reason(
    runtime: &Arc<dyn ProviderRuntime>,
    stop_reason: &str,
) -> bool {
    crate::compat::NormalizedStopReason::classify(runtime.profile().api_protocol(), stop_reason)
        .is_terminal()
}

/// The terminal evidence of one provider response. `max_tokens` is the
/// effective limit of the sealed request: the payload's own reservation, or
/// the bound provider default when the payload leaves it open. Reporting the
/// binding default while the wire carried a smaller reservation would
/// contradict the request this evidence belongs to.
pub(crate) fn termination_evidence(
    response: &InferenceResponse,
    terminal: bool,
    max_tokens: u64,
) -> TerminationEvidence {
    let output_tokens = response.usage.as_ref().and_then(|usage| usage.output_tokens);
    if terminal {
        TerminationEvidence {
            kind: TerminationKind::ProviderTerminal,
            stop_reason: Some(response.stop_reason.clone()),
            max_tokens: Some(max_tokens),
            output_tokens,
            length: matches!(
                response.stop_reason.as_str(),
                "max_tokens" | "length" | "max_output_tokens" | "MAX_TOKENS"
            ),
        }
    } else {
        TerminationEvidence {
            kind: TerminationKind::Unknown,
            stop_reason: (!response.stop_reason.is_empty()).then(|| response.stop_reason.clone()),
            max_tokens: Some(max_tokens),
            output_tokens,
            length: false,
        }
    }
}

/// A failure that provably happened before the provider was called.
///
/// The request never reached the wire, so it is not unknown remote debt:
/// `failure_result` records it as `never_dispatched` and releases the slot it
/// held instead of holding it as an unknown outcome. This is a local fact the
/// dispatch boundary knows, not a second failure taxonomy — `failure_status`
/// and `failure_result` still produce every status and termination kind.
#[derive(Debug)]
pub(crate) enum LocalDispatchError {
    /// No installed provider runtime can serve the sealed binding.
    NoProviderRuntime,
    /// The durable stream journal could not be opened before dispatch.
    JournalOpenFailed(StreamSinkError),
}

impl std::fmt::Display for LocalDispatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoProviderRuntime => {
                f.write_str("no installed provider runtime can serve this binding")
            }
            Self::JournalOpenFailed(error) => {
                write!(f, "stream journal could not be opened: {error}")
            }
        }
    }
}

impl std::error::Error for LocalDispatchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NoProviderRuntime => None,
            Self::JournalOpenFailed(error) => Some(error),
        }
    }
}

pub(crate) fn failure_status(error: &anyhow::Error) -> InferenceStatus {
    if let Some(rejection) = error.downcast_ref::<ProviderRejection>() {
        return InferenceStatus::Rejected {
            http_status: rejection.http_status,
        };
    }
    if let Some(wire_error) = error.downcast_ref::<ProviderWireError>() {
        return InferenceStatus::InvalidRequest {
            code: wire_error.code(),
        };
    }
    if let Some(local) = error.downcast_ref::<LocalDispatchError>() {
        return match local {
            // No installed runtime can serve the binding, so the provider is
            // unavailable exactly as the `runtime.available()` branch reports.
            LocalDispatchError::NoProviderRuntime => InferenceStatus::Unavailable,
            // The provider was reachable; the local durable journal failed.
            LocalDispatchError::JournalOpenFailed(_) => InferenceStatus::Failed,
        };
    }
    if never_connected(error) { return InferenceStatus::Unavailable; }
    InferenceStatus::Failed
}

/// No connection was made, so the request body never left this process.
fn never_connected(error: &anyhow::Error) -> bool {
    error.downcast_ref::<reqwest::Error>().is_some_and(reqwest::Error::is_connect)
}

pub(crate) fn failure_result(
    req: &InferenceRequest,
    purpose: RequestPurpose,
    error: &anyhow::Error,
    stream: Option<StreamEvidence>,
) -> InferenceResult {
    let status = failure_status(error);
    let termination = match status {
        InferenceStatus::Rejected { .. } => TerminationEvidence {
            kind: TerminationKind::TransportRejected,
            stop_reason: None,
            max_tokens: None,
            output_tokens: None,
            length: false,
        },
        InferenceStatus::InvalidRequest { .. } => TerminationEvidence::never_dispatched(),
        // A local failure that provably happened before the provider call is
        // never dispatched; its capacity releases instead of staying debt.
        _ if error.is::<LocalDispatchError>() || never_connected(error) => {
            TerminationEvidence::never_dispatched()
        }
        _ => TerminationEvidence::unknown(),
    };
    warn!(
        ?status,
        "provider inference did not produce a successful terminal result"
    );
    InferenceResult {
        request_id: req.request_id,
        status,
        response: None,
        effective: EffectiveInference::for_request(req),
        termination,
        purpose,
        stream,
        quota_headers: error
            .downcast_ref::<ProviderRejection>()
            .map(|rejection| rejection.ratelimit_headers.clone())
            .unwrap_or_default(),
    }
}

/// Record the observed context size of one completed call.
///
/// The size comes from what the provider reported, not from an estimate. Missing
/// input leaves planning demand unchanged and cannot create a lease, but an
/// existing lease still records this request's optional reported counters.
///
/// Reuse allowance stays bounded by reported input, with zero allowance for an
/// unreported cache counter. The raw observation retains missing, zero and
/// positive values separately, even if admission keeps an older demand. It
/// never establishes physical cache continuity, a hard reservation or billing.
fn observe_kv(
    domain: &Arc<ResourceDomain>,
    kv: &Arc<KvAllocator>,
    request: &InferenceRequest,
    purpose: RequestPurpose,
    usage: Option<&crate::request::TokenUsage>,
) {
    let reported_usage = ReportedKvUsage {
        request_id: request.request_id,
        input_tokens: usage.and_then(|usage| usage.input_tokens),
        cache_read_tokens: usage.and_then(|usage| usage.cache_read_tokens),
        cache_write_tokens: usage.and_then(|usage| usage.cache_write_tokens),
    };
    let context_id = residency_context(request);
    let Some(input_tokens) = reported_usage.input_tokens else {
        let mut pool = domain.kv_mut();
        if let Some(lease) = pool.leases.get_mut(&context_id) {
            lease.reported_usage = Some(reported_usage);
            lease.lease_revision += 1;
        }
        return;
    };
    let side = match purpose {
        RequestPurpose::Subject | RequestPurpose::External => LeaseSide::Main,
        _ => LeaseSide::Child,
    };
    // The handle belongs to the backend identity discovery established (engine
    // identity/incarnation, tokenizer, template, toolset) and to this exact
    // model. An engine rebuild, a re-rendered template or a model switch
    // invalidates every older handle instead of letting the new backend inherit
    // their residency. What was never observed stays unknown, so it neither
    // proves a match nor invents a change.
    let reusable_units = reported_usage
        .cache_read_tokens
        .map(|cached| cached.min(input_tokens))
        .unwrap_or(0);
    let domain_identity = domain.identity();
    let mut pool = domain.kv_mut();
    let mut identity = pool.identity.clone();
    identity.adopt(&ResidencyIdentity {
        engine_identity: Some(domain_identity.engine_identity),
        engine_incarnation: domain_identity.engine_incarnation,
        model: Some(request.provider_binding.model().to_string()),
        tokenizer_fingerprint: None,
        template_fingerprint: None,
        toolset_digest: None,
    });
    pool.invalidate_stale(&identity);
    let demand = LeaseDemand {
        context_id,
        side,
        window_units: input_tokens,
        reusable_units,
        recompute_units: input_tokens.saturating_sub(reusable_units),
        reported_usage: Some(reported_usage),
        return_probability: 0.5,
        priority: 0,
        identity,
        affinity_options: request
            .payload
            .native_options
            .keys()
            .filter(|option| crate::capability::is_residency_option(option.as_str()))
            .cloned()
            .collect(),
    };
    if let Err(error) = kv.acquire(&mut pool, demand) {
        tracing::debug!(%error, "context residency pool kept its current leases");
    }
}

/// The current wall clock in milliseconds.
pub(crate) fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;

    use crate::broker::{Broker, InferenceRecoverySource};
    use crate::capability::BackendCapabilitySnapshot;
    use crate::profile::{
        AuthBinding, BackendFamily, ProviderProfile, SamplingCapabilities, TransportKind,
        UsageFieldMapping,
    };
    use crate::registry::TokenCount;
    use crate::request::{
        InferenceMessage, InferencePayload, InferencePriority, ProviderBinding, ProviderRejection,
        TokenUsage, WireErrorCode,
    };
    use crate::resource::ResourceDomainIdentity;
    use crate::stream::{StreamBatch, StreamIdentity, StreamJournalSink};
    use shenko_types::ids::{ControllerEpoch, EntityId};
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::sync::oneshot;

    fn fixture_binding() -> ProviderBinding {
        ProviderBinding::Local {
            base_url: "http://127.0.0.1".into(),
            model: "counting-fixture".into(),
            allow_invalid_certs: false,
            serializer_revision: crate::local_provider::SERIALIZER_REVISION,
            default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
            request_timeout_ms: None,
        }
    }

    /// A runtime that counts how many requests actually reached it and can be
    /// told to drop the connection after specific ones leave.
    struct CountingRuntime {
        binding: ProviderBinding,
        complete_calls: AtomicU64,
        stream_calls: AtomicU64,
        reached: Mutex<Vec<EntityId>>,
        dropped: Mutex<HashSet<EntityId>>,
    }

    impl CountingRuntime {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                binding: fixture_binding(),
                complete_calls: AtomicU64::new(0),
                stream_calls: AtomicU64::new(0),
                reached: Mutex::new(Vec::new()),
                dropped: Mutex::new(HashSet::new()),
            })
        }

        /// After this request leaves, its connection drops before an outcome
        /// is known.
        fn drop_after_dispatch(&self, request_id: EntityId) {
            self.dropped.lock().expect("dropped set poisoned").insert(request_id);
        }

        fn reached_ids(&self) -> Vec<EntityId> {
            self.reached.lock().expect("reached set poisoned").clone()
        }
    }

    #[async_trait::async_trait]
    impl ProviderRuntime for CountingRuntime {
        fn profile(&self) -> &ProviderProfile {
            static PROFILE: std::sync::LazyLock<ProviderProfile> =
                std::sync::LazyLock::new(|| ProviderProfile {
                    profile_id: "local.openai.chat_completions".into(),
                    revision: crate::local_provider::SERIALIZER_REVISION,
                    backend_family: BackendFamily::OpenAiCompatible,
                    transport: TransportKind::HttpJson,
                    endpoint_origin: "http://127.0.0.1".into(),
                    model_id: "counting-fixture".into(),
                    api_version: None,
                    sdk: None,
                    request_schema_revision: crate::local_provider::SERIALIZER_REVISION,
                    response_schema_revision: crate::local_provider::SERIALIZER_REVISION,
                    gateway_profile: None,
                    beta_features: Vec::new(),
                    sampling: SamplingCapabilities::default(),
                    auth: AuthBinding::none(),
                    usage: UsageFieldMapping::default(),
                    native_namespaces: Vec::new(),
                    resource_domain_id: "default.unclassified".into(),
                    engine_incarnation: None,
                    default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
                    serializer_revision: crate::local_provider::SERIALIZER_REVISION,
                    local_request_timeout_ms: None,
                    process_generation: None,
                    api_protocol: None,
                    compat: None,
                });
            &PROFILE
        }

        fn binding(&self) -> ProviderBinding {
            self.binding.clone()
        }

        async fn complete(&self, request: &InferenceRequest) -> Result<InferenceResponse> {
            self.complete_calls.fetch_add(1, Ordering::SeqCst);
            self.reached.lock().expect("reached set poisoned").push(request.request_id);
            if self
                .dropped
                .lock()
                .expect("dropped set poisoned")
                .contains(&request.request_id)
            {
                return Err(anyhow::anyhow!(
                    "the connection dropped after the request left"
                ));
            }
            Ok(InferenceResponse {
                content: "counting fixture".into(),
                reasoning: None,
                stop_reason: "stop".into(),
                raw_response: r#"{"fixture":true,"stop_reason":"stop"}"#.into(),
                usage: Some(TokenUsage {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                }),
                ratelimit_headers: Vec::new(),
                citations: Vec::new(),
                tool_calls: vec![],
            })
        }

        async fn stream(
            &self,
            request: &InferenceRequest,
            _publisher: &BoundedStreamPublisher,
        ) -> Result<crate::stream::StreamOutcome> {
            self.stream_calls.fetch_add(1, Ordering::SeqCst);
            self.reached.lock().expect("reached set poisoned").push(request.request_id);
            if self
                .dropped
                .lock()
                .expect("dropped set poisoned")
                .contains(&request.request_id)
            {
                return Err(anyhow::anyhow!(
                    "the connection dropped after the request left"
                ));
            }
            Ok(crate::stream::StreamOutcome {
                response: InferenceResponse {
                    content: "counting fixture".into(),
                    reasoning: None,
                    stop_reason: "stop".into(),
                    raw_response: r#"{"fixture":true,"stop_reason":"stop"}"#.into(),
                    usage: None,
                    ratelimit_headers: Vec::new(),
                    citations: Vec::new(),
                    tool_calls: vec![],
                },
                events: 1,
                batches: 1,
            })
        }

        async fn count_tokens(&self, _request: &InferenceRequest) -> Result<TokenCount> {
            Err(anyhow::anyhow!("the fixture does not count tokens"))
        }

        async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
            Err(anyhow::anyhow!("the fixture does not probe"))
        }
    }

    /// A receipt owner that records every delivered result and can publish a
    /// recovered terminal result independently, like the durable ledger does.
    struct TestReceipt {
        request_id: EntityId,
        binding: ProviderBinding,
        payload: InferencePayload,
        recorded: Mutex<Vec<InferenceResult>>,
        terminal: Mutex<Option<InferenceResult>>,
    }

    impl TestReceipt {
        fn new(request: &InferenceRequest) -> Arc<Self> {
            Arc::new(Self {
                request_id: request.request_id,
                binding: request.provider_binding.clone(),
                payload: request.payload.clone(),
                recorded: Mutex::new(Vec::new()),
                terminal: Mutex::new(None),
            })
        }

        fn publish_terminal(&self, result: InferenceResult) {
            *self.terminal.lock().expect("terminal poisoned") = Some(result);
        }

        fn recorded(&self) -> Vec<InferenceResult> {
            self.recorded.lock().expect("recorded poisoned").clone()
        }
    }

    impl InferenceRecoverySource for TestReceipt {
        fn request_id(&self) -> EntityId {
            self.request_id
        }

        fn binding(&self) -> &ProviderBinding {
            &self.binding
        }

        fn payload(&self) -> &InferencePayload {
            &self.payload
        }

        fn read_terminal_result(&self) -> anyhow::Result<Option<InferenceResult>> {
            Ok(self.terminal.lock().expect("terminal poisoned").clone())
        }
    }

    impl InferenceReceiptSink for TestReceipt {
        fn may_dispatch(&self) -> anyhow::Result<DispatchFence> {
            Ok(DispatchFence::Send)
        }

        fn record(&self, result: &InferenceResult) -> anyhow::Result<()> {
            self.recorded.lock().expect("recorded poisoned").push(result.clone());
            Ok(())
        }
    }

    /// A durable stream journal whose open always fails before dispatch.
    struct FailingJournal;

    impl StreamJournalSink for FailingJournal {
        fn open_stream(&self, _request_id: EntityId, _binding: &ProviderBinding) -> Result<(), StreamSinkError> {
            Err(StreamSinkError::Journal("fixture journal is unavailable".into()))
        }

        fn append_batch(&self, _request_id: EntityId, _batch: &StreamBatch) -> Result<(), StreamSinkError> {
            Ok(())
        }

        fn append_terminal(&self, _request_id: EntityId, _terminal: &TerminationEvidence) -> Result<(), StreamSinkError> {
            Ok(())
        }

        fn close_stream(&self, _request_id: EntityId) -> Result<(), StreamSinkError> {
            Ok(())
        }
    }

    fn domain(capacity: u64) -> Arc<ResourceDomain> {
        ResourceDomain::new(
            ResourceDomainIdentity {
                domain_id: "dispatch-classification.test".into(),
                engine_identity: "counting-fixture".into(),
                engine_incarnation: None,
                epoch: 1,
            },
            capacity,
            crate::admission::CapacityProvenance::Configured,
            None,
            crate::admission::CapacityProvenance::Unknown,
        )
    }

    fn new_request(
        request_id: EntityId,
        binding: &ProviderBinding,
    ) -> (InferenceRequest, oneshot::Receiver<InferenceResult>) {
        let (result_tx, result_rx) = oneshot::channel();
        (
            InferenceRequest {
                request_id,
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: binding.clone(),
                priority: InferencePriority::Subject,
                epoch: ControllerEpoch(1),
                payload: InferencePayload {
                    system_prompt: "fixture system".into(),
                    messages: vec![InferenceMessage::text("user", "fixture input")],
                    max_tokens: Some(16),
                    tools: vec![],
                    native_options: BTreeMap::new(),
                },
                result_tx,
            },
            result_rx,
        )
    }

    /// A stream that delivered public text but no terminal response must not
    /// be reported to the subject as "no provider answer was observed".
    #[test]
    fn unknown_outcome_evidence_names_partial_streamed_output() {
        let (request, _rx) = new_request(EntityId::new(), &fixture_binding());
        let stream = StreamEvidence { events: 0, batches: 0, public_chunks: 3, journaled: false };
        let error = anyhow::anyhow!("connection reset mid-stream");
        let result = failure_result(&request, RequestPurpose::Subject, &error, Some(stream));
        assert!(result.response.is_none());
        let evidence = result.unknown_outcome_evidence();
        assert!(evidence.contains("partial streamed output was observed"), "{evidence}");
        assert!(evidence.contains("3 public text chunks"), "{evidence}");
    }

    /// The dispatch-boundary classification truth table. A local failure that
    /// provably happened before the provider was called is never dispatched;
    /// the pre-existing InvalidRequest mapping and the post-dispatch unknown
    /// outcome do not regress.
    #[test]
    fn failure_classification_keeps_never_dispatched_local_and_unknown_remote() {
        let (request, _rx) = new_request(EntityId::new(), &fixture_binding());

        // A local validation failure before dispatch stays never-dispatched.
        let wire = anyhow::Error::new(ProviderWireError::ReservedOption("temperature".into()));
        let result = failure_result(&request, RequestPurpose::Subject, &wire, None);
        assert_eq!(
            result.status,
            InferenceStatus::InvalidRequest {
                code: WireErrorCode::ReservedNativeOption
            }
        );
        assert_eq!(result.termination.kind, TerminationKind::NeverDispatched);
        assert_eq!(crate::health::inference_usability(&result), crate::health::BindingUsability::Unknown);

        // A real HTTP rejection stays transport-rejected.
        let rejection = anyhow::Error::new(ProviderRejection {
            http_status: 429,
            ratelimit_headers: vec![("retry-after".into(), "1".into())],
            raw_body: None,
        });
        let result = failure_result(&request, RequestPurpose::Subject, &rejection, None);
        assert_eq!(result.status, InferenceStatus::Rejected { http_status: 429 });
        assert_eq!(result.termination.kind, TerminationKind::TransportRejected);
        assert_eq!(crate::health::inference_usability(&result), crate::health::BindingUsability::Unavailable);
        assert_eq!(result.quota_headers, vec![("retry-after".to_string(), "1".to_string())]);

        let forbidden = anyhow::Error::new(ProviderRejection {
            http_status: 403, ratelimit_headers: vec![], raw_body: None,
        });
        let result = failure_result(&request, RequestPurpose::Subject, &forbidden, None);
        assert_eq!(crate::health::inference_usability(&result), crate::health::BindingUsability::BindingRejected);

        // A post-dispatch transport failure stays unknown.
        let dropped = anyhow::anyhow!("connection closed mid-response");
        let result = failure_result(&request, RequestPurpose::Subject, &dropped, None);
        assert_eq!(result.status, InferenceStatus::Failed);
        assert_eq!(result.termination.kind, TerminationKind::Unknown);
        assert_eq!(crate::health::inference_usability(&result), crate::health::BindingUsability::Unknown);

        // A connection that was never made is not an unknown remote outcome:
        // as one it held the only slot after the service was back.
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        let refused = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
            .block_on(reqwest::Client::builder().no_proxy().build().unwrap().get(format!("http://{closed}")).send()).unwrap_err();
        let result = failure_result(&request, RequestPurpose::Subject, &anyhow::Error::new(refused), None);
        assert_eq!(result.status, InferenceStatus::Unavailable);
        assert_eq!(result.termination.kind, TerminationKind::NeverDispatched);

        // The local dispatch-boundary failures map to never-dispatched.
        let missing = anyhow::Error::new(LocalDispatchError::NoProviderRuntime);
        let result = failure_result(&request, RequestPurpose::Subject, &missing, None);
        assert_eq!(result.status, InferenceStatus::Unavailable);
        assert_eq!(crate::health::inference_usability(&result), crate::health::BindingUsability::Unavailable);
        assert_eq!(result.termination.kind, TerminationKind::NeverDispatched);
        let journal = anyhow::Error::new(LocalDispatchError::JournalOpenFailed(
            StreamSinkError::Journal("journal gone".into()),
        ));
        let result = failure_result(&request, RequestPurpose::Subject, &journal, None);
        assert_eq!(result.status, InferenceStatus::Failed);
        assert_eq!(result.termination.kind, TerminationKind::NeverDispatched);
    }

    /// Issue #274: a runtime that is gone before dispatch consumes the slot.
    /// With C=1 the request never reaches a provider, its result is the typed
    /// unavailable outcome, the receipt records NeverDispatched, and the freed
    /// slot admits the next valid request.
    #[tokio::test(flavor = "current_thread")]
    async fn a_missing_provider_runtime_is_never_dispatched_and_releases_its_slot() -> anyhow::Result<()> {
        let registry = Arc::new(ProviderRegistry::new());
        let runtime = CountingRuntime::new();
        let epoch = registry.install(runtime.clone());
        let (broker, handle) = Broker::with_registry(Arc::clone(&registry), domain(1))?;
        let binding = handle.binding().clone();

        let (request_one, result_one_rx) = new_request(EntityId::new(), &binding);
        let request_one_id = request_one.request_id;
        let receipt_one = TestReceipt::new(&request_one);
        handle.submit_recorded(request_one, receipt_one.clone()).unwrap();

        // The request was submitted while the runtime existed; the runtime is
        // uninstalled before the broker drains the queue, so dispatch cannot
        // reach a provider.
        let profile_id = runtime.profile().profile_id.clone();
        assert!(registry.uninstall(&profile_id, epoch));
        let run = tokio::spawn(broker.run());

        let result_one = tokio::time::timeout(Duration::from_secs(2), result_one_rx)
            .await
            .expect("the admitted request answers")
            .expect("the request delivered its result");
        assert_eq!(result_one.request_id, request_one_id);
        assert_eq!(result_one.status, InferenceStatus::Unavailable);
        assert_eq!(result_one.termination.kind, TerminationKind::NeverDispatched);
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.stream_calls.load(Ordering::SeqCst), 0);
        assert!(runtime.reached_ids().is_empty());
        assert_eq!(handle.active_count(), 0);
        let recorded = receipt_one.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].termination.kind, TerminationKind::NeverDispatched);
        assert_eq!(recorded[0].status, InferenceStatus::Unavailable);

        // The released slot admits the next valid request on a reinstalled
        // runtime; the C=1 budget is not permanently held.
        registry.install(runtime.clone());
        let (request_two, result_two_rx) = new_request(EntityId::new(), &binding);
        handle.submit(request_two).unwrap();
        let result_two = tokio::time::timeout(Duration::from_secs(2), result_two_rx)
            .await
            .expect("the second request answers")
            .expect("the second request delivered its result");
        assert_eq!(result_two.status, InferenceStatus::Success);
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.reached_ids().len(), 1);
        assert_eq!(handle.active_count(), 0);

        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("the broker drains")
            .expect("the broker exits");
        Ok(())
    }

    /// Issue #274: the durable stream journal fails before the provider is
    /// called, so the streamed request is never dispatched and its slot frees.
    #[tokio::test(flavor = "current_thread")]
    async fn a_stream_journal_open_failure_is_never_dispatched_and_releases_its_slot() -> anyhow::Result<()> {
        let registry = Arc::new(ProviderRegistry::new());
        let runtime = CountingRuntime::new();
        registry.install(runtime.clone());
        let (broker, handle) = Broker::with_registry(registry, domain(1))?;
        let binding = handle.binding().clone();

        let (request, result_rx) = new_request(EntityId::new(), &binding);
        let request_id = request.request_id;
        let receipt = TestReceipt::new(&request);
        handle
            .submit_stream_recorded(
                request,
                StreamIdentity {
                    literal_content: false,
                    direct_content: false,
                    message_id: EntityId::new().to_string(),
                    part_id: "text/0".into(),
                    stream_id: request_id,
                    attempt_id: EntityId::new(),
                },
                Some(Arc::new(FailingJournal)),
                None,
                receipt.clone(),
            )
            .expect("the streamed submission is admitted");
        let run = tokio::spawn(broker.run());

        let result = tokio::time::timeout(Duration::from_secs(2), result_rx)
            .await
            .expect("the streamed request answers")
            .expect("the request delivered its result");
        assert_eq!(result.status, InferenceStatus::Failed);
        assert_eq!(result.termination.kind, TerminationKind::NeverDispatched);
        assert_eq!(runtime.stream_calls.load(Ordering::SeqCst), 0);
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 0);
        assert!(runtime.reached_ids().is_empty());
        assert_eq!(handle.active_count(), 0);
        let recorded = receipt.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].termination.kind, TerminationKind::NeverDispatched);
        assert_eq!(recorded[0].status, InferenceStatus::Failed);

        // The released slot admits the next valid request.
        let (request_two, result_two_rx) = new_request(EntityId::new(), &binding);
        handle.submit(request_two).unwrap();
        let result_two = tokio::time::timeout(Duration::from_secs(2), result_two_rx)
            .await
            .expect("the second request answers")
            .expect("the second request delivered its result");
        assert_eq!(result_two.status, InferenceStatus::Success);
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 1);

        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("the broker drains")
            .expect("the broker exits");
        Ok(())
    }

    /// The control case that must not regress: a request that actually left
    /// and then dropped its connection stays unknown, keeps its C=1 slot, and
    /// only original terminal evidence releases it.
    #[tokio::test(flavor = "current_thread")]
    async fn a_dropped_connection_after_dispatch_stays_unknown_until_reconciled() -> anyhow::Result<()> {
        let registry = Arc::new(ProviderRegistry::new());
        let runtime = CountingRuntime::new();
        registry.install(runtime.clone());
        let (broker, handle) = Broker::with_registry(registry, domain(1))?;
        let binding = handle.binding().clone();

        let (request, result_rx) = new_request(EntityId::new(), &binding);
        let request_id = request.request_id;
        let effective = EffectiveInference::for_request(&request);
        let receipt = TestReceipt::new(&request);
        runtime.drop_after_dispatch(request_id);
        handle.submit_recorded(request, receipt.clone()).unwrap();
        let run = tokio::spawn(broker.run());

        let result = tokio::time::timeout(Duration::from_secs(2), result_rx)
            .await
            .expect("the dropped request answers")
            .expect("the request delivered its result");
        assert_eq!(result.status, InferenceStatus::Failed);
        assert_eq!(result.termination.kind, TerminationKind::Unknown);
        // The provider was called; its outcome is unknown and the slot holds.
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(runtime.reached_ids(), vec![request_id]);
        assert_eq!(handle.active_count(), 1);
        let recorded = receipt.recorded();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].termination.kind, TerminationKind::Unknown);

        // A second request queues behind the occupied slot instead of entering.
        let (request_two, mut result_two_rx) = new_request(EntityId::new(), &binding);
        handle.submit(request_two).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(150), &mut result_two_rx)
                .await
                .is_err(),
            "the queued request must not be admitted while the slot is held"
        );
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 1);
        assert_eq!(handle.active_count(), 1);

        // Original terminal evidence ends the debt and frees the slot.
        receipt.publish_terminal(InferenceResult {
            request_id,
            status: InferenceStatus::Success,
            response: None,
            effective,
            termination: TerminationEvidence {
                kind: TerminationKind::ProviderTerminal,
                stop_reason: Some("stop".into()),
                max_tokens: Some(16),
                output_tokens: Some(1),
                length: false,
            },
            purpose: RequestPurpose::Subject,
            stream: None,
            quota_headers: Vec::new(),
        });
        handle.reconcile_recorded(request_id).unwrap();

        let result_two = tokio::time::timeout(Duration::from_secs(2), result_two_rx)
            .await
            .expect("the queued request answers")
            .expect("the queued request delivered its result");
        assert_eq!(result_two.status, InferenceStatus::Success);
        assert_eq!(runtime.complete_calls.load(Ordering::SeqCst), 2);
        assert_eq!(handle.active_count(), 0);

        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .expect("the broker drains")
            .expect("the broker exits");
        Ok(())
    }

    async fn read_http_request(socket: &mut tokio::net::TcpStream) -> Result<(Vec<u8>, Vec<u8>)> {
        use tokio::io::AsyncReadExt as _;

        let mut wire = Vec::new();
        loop {
            anyhow::ensure!(socket.read_buf(&mut wire).await? > 0, "incomplete HTTP request");
            let Some(end) = wire.windows(4).position(|part| part == b"\r\n\r\n") else { continue };
            let headers = std::str::from_utf8(&wire[..end])?;
            let length: usize = headers.lines().find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length").then_some(value.trim())
            }).map(str::parse).transpose()?.unwrap_or_default();
            let total = end + 4 + length;
            if wire.len() < total {
                continue;
            }
            return Ok((wire[..end].to_vec(), wire[end + 4..total].to_vec()));
        }
    }

    fn read_chat_body(headers: Vec<u8>, body: Vec<u8>) -> Result<serde_json::Value> {
        use anyhow::Context as _;

        let headers = std::str::from_utf8(&headers)?;
        anyhow::ensure!(headers.starts_with("POST /v1/chat/completions HTTP/1.1"));
        let length: usize = headers.lines().find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length").then_some(value.trim())
        }).context("missing content length")?.parse()?;
        anyhow::ensure!(length == body.len(), "incomplete HTTP body");
        Ok(serde_json::from_slice(&body)?)
    }

    async fn read_chat_request(socket: &mut tokio::net::TcpStream) -> Result<serde_json::Value> {
        let (headers, body) = read_http_request(socket).await?;
        read_chat_body(headers, body)
    }

    #[tokio::test]
    async fn local_stream_renews_on_reasoning_and_text_across_the_original_deadline() -> Result<()> {
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let provider = crate::local_provider::LocalModelProvider::new(
            format!("http://{}", listener.local_addr()?), "stream-progress".into(),
        ).with_request_timeout_ms(1_200)?;
        let (request, _result) = new_request(EntityId::new(), &provider.binding());
        let publisher = BoundedStreamPublisher::new(request.request_id, StreamIdentity::default(), None, None);
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await?;
            let request = read_chat_request(&mut socket).await?;
            anyhow::ensure!(request["stream"] == true);
            let deltas = [("reasoning", "one"), ("reasoning_content", "two"), ("content", "three"), ("content", "four")];
            let mut frames: Vec<String> = deltas.into_iter().map(|(key, text)| {
                let frame = serde_json::json!({"choices": [{"delta": {(key): text}}]});
                format!("data: {frame}\n\n")
            }).collect();
            frames.push("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".into());
            let length: usize = frames.iter().map(String::len).sum();
            let headers = format!("HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {length}\r\n\r\n");
            socket.write_all(headers.as_bytes()).await?;
            for frame in frames {
                tokio::time::sleep(Duration::from_millis(420)).await;
                socket.write_all(frame.as_bytes()).await?;
            }
            socket.shutdown().await?;
            Ok::<_, anyhow::Error>(())
        });
        let outcome = tokio::time::timeout(Duration::from_secs(10), provider.stream(&request, &publisher)).await??;
        server.await??;
        assert_eq!(outcome.response.reasoning.as_deref(), Some("onetwo"));
        assert_eq!(outcome.response.content, "threefour");
        assert_eq!(outcome.response.stop_reason, "stop");
        Ok(())
    }

    /// A real HTTP reader deadline closes only our observation. The recorded
    /// unknown outcome keeps its charge, and a new timeout configuration may
    /// not reinterpret the request that already crossed the send boundary.
    #[test]
    fn local_http_deadline_keeps_the_frozen_request_and_unknown_debt() -> Result<()> {
        use crate::error_sink::{RuntimeErrorReport, RuntimeErrorSink};
        use std::sync::atomic::AtomicUsize;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        #[derive(Default)]
        struct Observations {
            terminals: parking_lot::Mutex<Vec<TerminationEvidence>>,
            errors: parking_lot::Mutex<Vec<RuntimeErrorReport>>,
        }
        impl RuntimeErrorSink for Observations {
            fn journal_runtime_error(&self, report: &RuntimeErrorReport) -> Result<()> {
                self.errors.lock().push(report.clone());
                Ok(())
            }
        }
        impl StreamJournalSink for Observations {
            fn open_stream(&self, _: EntityId, _: &ProviderBinding) -> Result<(), StreamSinkError> { Ok(()) }
            fn append_batch(&self, _: EntityId, _: &StreamBatch) -> Result<(), StreamSinkError> { Ok(()) }
            fn append_terminal(&self, _: EntityId, terminal: &TerminationEvidence) -> Result<(), StreamSinkError> {
                self.terminals.lock().push(terminal.clone());
                Ok(())
            }
            fn close_stream(&self, _: EntityId) -> Result<(), StreamSinkError> { Ok(()) }
        }

        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (body_tx, body_rx) = tokio::sync::oneshot::channel();
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
            let metrics_probes = Arc::new(AtomicUsize::new(0));
            let server_metrics_probes = Arc::clone(&metrics_probes);
            let server = tokio::spawn(async move {
                let mut connections = tokio::task::JoinSet::new();
                let mut body_tx = Some(body_tx);
                loop {
                    tokio::select! {
                        _accepted = listener.accept() => {
                            let (mut socket, _) = _accepted?;
                            let (headers, body) = read_http_request(&mut socket).await?;
                            if headers.starts_with(b"GET /metrics HTTP/1.1") {
                                server_metrics_probes.fetch_add(1, Ordering::SeqCst);
                                connections.spawn(async move {
                                    // A real engine still has the timed-out request
                                    // running. These paired samples are therefore
                                    // deliberately non-idle and cannot settle debt.
                                    let body = "vllm:num_requests_running{model_name=\"timeout-fixture\",engine=\"0\"} 1\nvllm:num_requests_waiting{model_name=\"timeout-fixture\",engine=\"0\"} 0\n";
                                    let headers = format!("HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n", body.len());
                                    socket.write_all(headers.as_bytes()).await?;
                                    socket.write_all(body.as_bytes()).await?;
                                    socket.shutdown().await?;
                                    Ok::<_, anyhow::Error>(())
                                });
                                continue;
                            }
                            let body = read_chat_body(headers, body)?;
                            body_tx.take().expect("only one inference request")
                                .send(body).map_err(|_| anyhow::anyhow!("request body receiver dropped"))?;
                            connections.spawn(async move {
                                // The endpoint has accepted the exact real HTTP request but
                                // provides no terminal answer before the configured deadline.
                                socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").await?;
                                // An active connection producing only heartbeats and empty deltas
                                // must reach the same idle deadline as a silent peer.
                                let frame = ": keepalive\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"\"}}],\"usage\":{\"completion_tokens\":1}}\n\n";
                                let chunk = format!("{:x}\r\n{}\r\n", frame.len(), frame);
                                loop {
                                    if socket.write_all(chunk.as_bytes()).await.is_err() { break; }
                                    tokio::time::sleep(Duration::from_millis(75)).await;
                                }
                                let mut tail = Vec::new();
                                if let Err(error) = socket.read_to_end(&mut tail).await {
                                    anyhow::ensure!(error.kind() == std::io::ErrorKind::ConnectionReset, "{error}");
                                }
                                anyhow::ensure!(tail.is_empty());
                                Ok::<_, anyhow::Error>(())
                            });
                        }
                        _ = &mut stop_rx => break,
                    }
                }
                connections.shutdown().await;
                Ok::<_, anyhow::Error>(listener)
            });

            let original = crate::local_provider::LocalModelProvider::new(format!("http://{address}"), "timeout-fixture".into());
            let default = original.binding();
            anyhow::ensure!(default.local_request_timeout_ms() == Some(180_000));
            anyhow::ensure!(default.profile_revision() == 5);
            let mut historical_json = serde_json::to_value(&default)?;
            historical_json["serializer_revision"] = 3.into();
            historical_json.as_object_mut().unwrap().remove("request_timeout_ms");
            let historical: ProviderBinding = serde_json::from_value(historical_json.clone())?;
            anyhow::ensure!(serde_json::to_value(&historical)? == historical_json);
            anyhow::ensure!(historical.local_request_timeout_ms() == Some(180_000));
            anyhow::ensure!(!historical.same_transport(&default));
            let provider = original.with_request_timeout_ms(500)?;
            let binding = provider.binding();
            anyhow::ensure!(binding.profile_revision() == 5 && provider.profile().revision == 5);
            anyhow::ensure!(serde_json::to_value(&binding)?["request_timeout_ms"] == 500);
            let changed = provider.clone().with_request_timeout_ms(900)?.binding();
            anyhow::ensure!(!binding.same_transport(&changed));
            let (broker, handle) = Broker::with_local_provider(provider, 1)?;
            let observations = Arc::new(Observations::default());
            handle.set_runtime_error_sink(observations.clone());
            let request_id = EntityId::new();
            let (request, result_rx) = new_request(request_id, &binding);
            let agent_id = request.agent_id;
            let receipt = TestReceipt::new(&request);
            handle.submit_stream_recorded(request, StreamIdentity::default(),
                Some(observations.clone()), None, receipt.clone())?;
            let run = tokio::spawn(broker.run());
            let result = tokio::time::timeout(Duration::from_secs(5), result_rx).await??;
            let body = tokio::time::timeout(Duration::from_secs(5), body_rx).await??;
            anyhow::ensure!(body["stream"] == true && body["model"] == "timeout-fixture");
            anyhow::ensure!(result.request_id == request_id && result.effective.provider_binding == binding);
            anyhow::ensure!(result.status == InferenceStatus::Failed && result.termination.kind == TerminationKind::Unknown);
            anyhow::ensure!(receipt.recorded().len() == 1 && receipt.recorded()[0].termination.kind == TerminationKind::Unknown);
            anyhow::ensure!(observations.terminals.lock().as_slice() == std::slice::from_ref(&result.termination));
            {
                let errors = observations.errors.lock();
                // This candidate reports the typed transport cause once.
                // The separate stream/E1 Unknown facts above and the retained
                // slot/no-redispatch checks below remain independent of that
                // best-effort diagnostic; no cause report proves settlement.
                let [timeout] = errors.as_slice() else {
                    anyhow::bail!("expected one typed timeout report, got {errors:?}");
                };
                anyhow::ensure!(timeout.code == "INFERENCE_TRANSPORT_TIMEOUT"
                    && timeout.request_id == request_id && timeout.agent_id == agent_id
                    && timeout.message.contains("no new model output for 500 ms")
                    && timeout.message.contains("remote termination is unconfirmed"),
                    "unexpected timeout report: {timeout:?}");
            }
            anyhow::ensure!(handle.active_count() == 1);
            handle.reconcile_recorded(request_id)?;
            anyhow::ensure!(handle.active_count() == 1, "no terminal evidence can release this debt");
            let (rebound, _) = new_request(request_id, &changed);
            anyhow::ensure!(handle.submit_recorded(rebound, receipt).is_err());
            let (queued, mut queued_rx) = new_request(EntityId::new(), &binding);
            handle.submit(queued)?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while metrics_probes.load(Ordering::SeqCst) == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await?;
            anyhow::ensure!(handle.active_count() == 1,
                "non-idle engine evidence may not release unknown debt");
            anyhow::ensure!(tokio::time::timeout(Duration::from_millis(150), &mut queued_rx).await.is_err());
            stop_tx.send(()).map_err(|_| anyhow::anyhow!("fixture server stopped early"))?;
            let listener = tokio::time::timeout(Duration::from_secs(5), server).await???;
            anyhow::ensure!(tokio::time::timeout(Duration::from_millis(150), listener.accept()).await.is_err(),
                "a timeout may not redispatch the original or spend a second slot");
            anyhow::ensure!(handle.active_count() == 1);
            run.abort();
            let _ = run.await;

            // Upgrade recovery: a historical legacy Local binding sealed before
            // default_max_tokens / request_timeout_ms / serializer_revision
            // changed must still map to its physical resource domain during
            // register_recovered while same_transport and for_binding remain strict.
            let upgraded_provider = crate::local_provider::LocalModelProvider::new(
                format!("http://{address}/"),
                "timeout-fixture".into(),
            )
            .with_request_timeout_ms(600_000)?;
            let (_upgraded_broker, upgraded_handle) =
                Broker::with_local_provider(upgraded_provider, 2)?;
            let legacy_pre_upgrade = ProviderBinding::Local {
                base_url: format!("http://{address}"),
                model: "timeout-fixture".into(),
                allow_invalid_certs: false,
                serializer_revision: 3,
                default_max_tokens: 4096,
                request_timeout_ms: None,
            };
            anyhow::ensure!(!upgraded_handle.binding().same_transport(&legacy_pre_upgrade));
            anyhow::ensure!(upgraded_handle.for_binding(&legacy_pre_upgrade).is_err());
            let (legacy_req, _) = new_request(EntityId::new(), &legacy_pre_upgrade);
            let legacy_receipt = TestReceipt::new(&legacy_req);
            upgraded_handle.register_recovered(legacy_receipt)?;
            anyhow::ensure!(upgraded_handle.active_count() == 1);
            anyhow::ensure!(upgraded_handle.domain().compute_budget().unknown_charged == 1);

            let unrelated_legacy = ProviderBinding::Local {
                base_url: "http://127.0.0.1:1".into(),
                model: "timeout-fixture".into(),
                allow_invalid_certs: false,
                serializer_revision: 3,
                default_max_tokens: 4096,
                request_timeout_ms: None,
            };
            let (unrelated_req, _) = new_request(EntityId::new(), &unrelated_legacy);
            let Err(unrelated_err) =
                upgraded_handle.register_recovered(TestReceipt::new(&unrelated_req))
            else {
                anyhow::bail!("unrelated legacy endpoint must not map to this domain");
            };
            anyhow::ensure!(unrelated_err
                .to_string()
                .contains("original legacy binding has no resource-domain mapping"),
                "unexpected unrelated legacy mapping error: {unrelated_err}");
            Ok(())
        })
    }

    /// The engine's own telemetry reports no in-flight compute after a
    /// request timed out. That idle evidence is the adapter's release proof:
    /// the retained unknown charge returns and the single slot is
    /// dispatchable again — no timeout, restart or reinterpretation of the
    /// original sealed request.
    #[test]
    fn engine_idle_evidence_releases_the_unknown_charge_and_redispatches_the_slot() -> Result<()> {
        use super::super::broker::Broker;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (signal_tx, mut signals) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                let mut inference_connections = 0_usize;
                loop {
                    tokio::select! {
                        _accepted = listener.accept() => {
                            let (mut socket, _) = _accepted?;
                            let mut first = [0_u8; 1];
                            if socket.peek(&mut first).await? == 0 { continue; }
                            let (mime, body) = if first == *b"G" {
                                let mut headers = Vec::new();
                                while !headers.ends_with(b"\r\n\r\n") {
                                    headers.push(socket.read_u8().await?);
                                }
                                assert!(headers.starts_with(b"GET /metrics "));
                                signal_tx.send("idle_evidence").unwrap();
                                // Engine-scoped gauges: no model_name label, the
                                // figure counts the whole engine replica.
                                (
                                    "text/plain",
                                    "vllm:num_requests_running{engine=\"0\"} 0.0\nvllm:num_requests_waiting{engine=\"0\"} 0.0\n".to_string(),
                                )
                            } else {
                                let (headers, body_bytes) = read_http_request(&mut socket).await?;
                                let _request = read_chat_body(headers, body_bytes)?;
                                inference_connections += 1;
                                if inference_connections == 1 {
                                    // The timed-out request never completes.
                                    signal_tx.send("timeout_dispatch").unwrap();
                                    socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").await?;
                                    loop {
                                        let frame = ": keepalive\n\n";
                                        let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
                                        if socket.write_all(chunk.as_bytes()).await.is_err() { break; }
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                    continue;
                                }
                                signal_tx.send("release_dispatch").unwrap();
                                // A plain (non-streamed) completion: the broker
                                // re-admitted this request on the released slot
                                // and it answers in one JSON body.
                                let body = concat!(
                                    "{\"id\":\"idle-released\",\"choices\":[{\"message\":",
                                    "{\"role\":\"assistant\",\"content\":\"idle released\"},",
                                    "\"finish_reason\":\"stop\"}],",
                                    "\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":7}}"
                                );
                                ("application/json", body.to_string())
                            };
                            if mime == "text/plain" {
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\ncontent-type: {mime}; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                socket.write_all(response.as_bytes()).await?;
                                socket.shutdown().await?;
                            } else {
                                // The non-streamed answer is a JSON body, not an
                                // event stream.
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                socket.write_all(response.as_bytes()).await?;
                                socket.shutdown().await?;
                            }
                        }
                        _ = &mut stop_rx => break,
                    }
                }
                Ok::<_, anyhow::Error>(listener)
            });

            let provider = crate::local_provider::LocalModelProvider::new(
                format!("http://{address}"), "timeout-fixture".into(),
            ).with_request_timeout_ms(500)?;
            let binding = provider.binding();
            let (broker, handle) = Broker::with_local_provider(provider, 1)?;
            let run = tokio::spawn(broker.run());

            let request_id = EntityId::new();
            let (request, result_rx) = new_request(request_id, &binding);
            let receipt = TestReceipt::new(&request);
            handle.submit_recorded(request, receipt.clone())?;
            tokio::time::timeout(Duration::from_secs(10), async {
                assert_eq!(signals.recv().await, Some("timeout_dispatch"));
                let result = result_rx.await.map_err(|_| anyhow::anyhow!("receiver dropped"))?;
                assert_eq!(result.request_id, request_id);
                assert_eq!(result.status, InferenceStatus::Failed);
                assert_eq!(result.termination.kind, TerminationKind::Unknown);
                Ok::<(), anyhow::Error>(())
            }).await??;
            assert_eq!(handle.active_count(), 1, "the unknown outcome keeps its charge");

            let (queued, queued_rx) = new_request(EntityId::new(), &binding);
            handle.submit(queued)?;
            tokio::time::timeout(Duration::from_secs(20), async {
                assert_eq!(signals.recv().await, Some("idle_evidence"));
                assert_eq!(signals.recv().await, Some("release_dispatch"));
                let result = queued_rx.await.map_err(|_| anyhow::anyhow!("receiver dropped"))?;
                assert_eq!(result.status, InferenceStatus::Success);
                Ok::<(), anyhow::Error>(())
            }).await.expect("engine-idle evidence must release the debt and redispatch the slot")?;
            assert_eq!(handle.active_count(), 0, "released debt and the terminal charge are both gone");
            assert_eq!(handle.domain().compute_budget().unknown_charged, 0);

            handle.request_stop();
            tokio::time::timeout(Duration::from_secs(5), run).await?.map_err(|_| anyhow::anyhow!("broker run failed"))?;
            stop_tx.send(()).map_err(|_| anyhow::anyhow!("fixture server stopped early"))?;
            tokio::time::timeout(Duration::from_secs(5), server).await???;
            let recorded = receipt.recorded();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].termination.kind, TerminationKind::Unknown);
            Ok(())
        })
    }

    #[test]
    fn error_excerpt_sanitizes_secrets_and_urls_and_bounds_length() {
        let raw = "Bad request:\nBearer sk-live-secret12345 url=https://user:pass@example.com/v1?api_key=abc123&x=1 key=topsecret";
        let excerpt = sanitize_error_excerpt(raw, 400);
        assert!(!excerpt.contains('\n'));
        assert!(!excerpt.contains("sk-live-secret12345"));
        assert!(!excerpt.contains("user:pass"));
        assert!(!excerpt.contains("abc123"));
        assert!(!excerpt.contains("topsecret"));
        assert!(excerpt.contains("[redacted]"));

        let long = "a".repeat(500);
        let bounded = sanitize_error_excerpt(&long, 400);
        assert_eq!(bounded.chars().count(), 403);
        assert!(bounded.ends_with("..."));
    }

    /// A slow engine must not delay the shared dispatch loop: the idle probe
    /// runs off the loop, so another request settles and the broker stops
    /// while the probe is still in flight.
    #[test]
    fn a_slow_idle_probe_does_not_block_the_shared_dispatch_loop() -> Result<()> {
        use super::super::broker::Broker;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (signal_tx, mut signals) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
            // The first inference connection is the request that times out;
            // every later one answers in one JSON body.
            let inference_connections = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();
            let server = tokio::spawn(async move {
                // Connections are served concurrently: a slow telemetry read
                // must not hold the next request's connection hostage, which
                // is the same isolation the broker owes its own dispatch loop.
                let mut connections = tokio::task::JoinSet::new();
                loop {
                    tokio::select! {
                        _accepted = listener.accept() => {
                            let (mut socket, _) = _accepted?;
                            let mut first = [0_u8; 1];
                            if socket.peek(&mut first).await? == 0 { continue; }
                            let signal_tx = signal_tx.clone();
                            if first == *b"G" {
                                let mut headers = Vec::new();
                                while !headers.ends_with(b"\r\n\r\n") {
                                    headers.push(socket.read_u8().await?);
                                }
                                    let telemetry = headers.starts_with(b"GET /metrics ");
                                    let body = if telemetry {
                                        concat!(
                                        "vllm:cache_config_info{block_size=\"2048\",enable_prefix_caching=\"True\",engine=\"0\",num_gpu_blocks=\"740\"} 1.0\n",
                                        "vllm:num_requests_running{engine=\"0\"} 0.0\nvllm:num_requests_waiting{engine=\"0\"} 0.0\n"
                                        )
                                    } else {
                                        // Any other control-plane read is a
                                        // plain empty answer; only /metrics
                                        // carries the pool and idle figures.
                                        "{\"object\":\"list\",\"data\":[]}"
                                    };
                                    let mime = if telemetry { "text/plain; version=0.0.4" } else { "application/json" };
                                connections.spawn(async move {
                                        if telemetry { signal_tx.send("slow_probe").unwrap(); }
                                    tokio::time::sleep(Duration::from_millis(2_500)).await;
                                    let response = format!(
                                            "HTTP/1.1 200 OK\r\ncontent-type: {mime}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                        body.len()
                                    );
                                    socket.write_all(response.as_bytes()).await?;
                                    socket.shutdown().await?;
                                    Ok::<_, anyhow::Error>(())
                                });
                                continue;
                                }
                            let ordinal = inference_connections.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                            let timed_out = ordinal == 0;
                            connections.spawn(async move {
                                signal_tx.send(if timed_out { "timeout_dispatch" } else { "queued_dispatch" }).unwrap();
                                if timed_out {
                                    // The first request never completes.
                                    socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n").await?;
                                    loop {
                                        let frame = ": keepalive\n\n";
                                        let chunk = format!("{:x}\r\n{frame}\r\n", frame.len());
                                        if socket.write_all(chunk.as_bytes()).await.is_err() { break; }
                                        tokio::time::sleep(Duration::from_millis(50)).await;
                                    }
                                    return Ok(());
                                }
                                let (headers, body_bytes) = read_http_request(&mut socket).await?;
                                let _request = read_chat_body(headers, body_bytes)?;
                                let body = concat!(
                                    "{\"id\":\"slow-domain\",\"choices\":[{\"message\":",
                                    "{\"role\":\"assistant\",\"content\":\"served\"},",
                                    "\"finish_reason\":\"stop\"}],",
                                    "\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":7}}"
                                );
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                    body.len()
                                );
                                socket.write_all(response.as_bytes()).await?;
                                socket.shutdown().await?;
                                Ok::<_, anyhow::Error>(())
                            });
                        }
                        _ = &mut stop_rx => break,
                    }
                }
                while connections.join_next().await.is_some() {}
                Ok::<_, anyhow::Error>(listener)
            });

            let provider = crate::local_provider::LocalModelProvider::new(
                format!("http://{address}"), "slow-fixture".into(),
            ).with_request_timeout_ms(400)?;
            let binding = provider.binding();
            // The single slot is held by the unknown debt, so the queued
            // request keeps the check scheduled while the probe is in flight.
            let (broker, handle) = Broker::with_local_provider(provider, 1)?;
            let run = tokio::spawn(broker.run());

            let (request, result_rx) = new_request(EntityId::new(), &binding);
            let receipt = TestReceipt::new(&request);
            handle.submit_recorded(request, receipt.clone())?;
            tokio::time::timeout(Duration::from_secs(10), async {
                // Wait for the dispatch of the request that will time out.
                while signals.recv().await != Some("timeout_dispatch") {}
                Ok::<(), anyhow::Error>(())
            }).await??;
            let unknown = result_rx.await.map_err(|_| anyhow::anyhow!("receiver dropped"))?;
            assert_eq!(unknown.termination.kind, TerminationKind::Unknown);
            assert_eq!(handle.active_count(), 1, "the unknown outcome keeps its charge");

            let (queued, queued_rx) = new_request(EntityId::new(), &binding);
            handle.submit(queued)?;
            // The probe of the unreachable engine is now in flight.
            while signals.recv().await != Some("slow_probe") {}

            // Stopping waits for neither the probe nor the blocked queue: the
            // queued request settles as a queued cancellation and the runner
            // returns while the probe is still outstanding.
            handle.request_stop();
            let cancelled = tokio::time::timeout(Duration::from_millis(1_500), queued_rx)
                .await
                .expect("a slow idle probe must not delay the queued cancellation")
                .map_err(|_| anyhow::anyhow!("receiver dropped"))?;
            assert_eq!(cancelled.status, InferenceStatus::Cancelled);
            assert_eq!(cancelled.termination.kind, TerminationKind::NeverDispatched);
            tokio::time::timeout(Duration::from_millis(1_500), run)
                .await
                .expect("a slow idle probe must not delay stop handling")
                .map_err(|_| anyhow::anyhow!("broker run failed"))?;
            stop_tx.send(()).map_err(|_| anyhow::anyhow!("fixture server stopped early"))?;
            tokio::time::timeout(Duration::from_secs(5), server).await???;
            assert_eq!(receipt.recorded().len(), 1);
            Ok(())
        })
    }

    /// The concurrent fixture server: telemetry probes and inference wires are
    /// served side by side, so a slow probe never holds a wire hostage.
    async fn wedge_fixture(
        listener: tokio::net::TcpListener,
        signal_tx: tokio::sync::mpsc::UnboundedSender<&'static str>,
        wire_tx: tokio::sync::mpsc::UnboundedSender<u8>,
        idle: Arc<std::sync::atomic::AtomicBool>,
        mut stop_rx: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<()> {
        let mut connections = tokio::task::JoinSet::new();
        loop {
            tokio::select! {
                _accepted = listener.accept() => {
                    let (socket, _) = _accepted?;
                    let mut first = [0_u8; 1];
                    if socket.peek(&mut first).await? == 0 { continue; }
                    let signal_tx = signal_tx.clone();
                    let wire_tx = wire_tx.clone();
                    let idle = Arc::clone(&idle);
                    connections.spawn(async move {
                        wedge_connection(socket, first[0], signal_tx, wire_tx, idle).await
                    });
                }
                _ = &mut stop_rx => break,
            }
        }
        while connections.join_next().await.is_some() {}
        Ok(())
    }
    /// The production gauge shape: one running and one waiting sample per
    /// engine and model, following one shared idle flag.
    fn wedge_gauge_body(idle: bool) -> String {
        let running = u8::from(!idle);
        format!(
            "vllm:num_requests_running{{model_name=\"fixture\",engine=\"0\"}} {running}.0\nvllm:num_requests_waiting{{model_name=\"fixture\",engine=\"0\"}} 0.0\n"
        )
    }

    /// One JSON completion for a freed slot.
    fn wedge_answer_body() -> &'static str {
        concat!(
            "{\"id\":\"freed-slot\",\"choices\":[{\"message\":",
            "{\"role\":\"assistant\",\"content\":\"served\"},",
            "\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":7}}"
        )
    }

    /// Serve one fixture connection: a telemetry probe or an inference wire.
    async fn wedge_connection(
        mut socket: tokio::net::TcpStream,
        first: u8,
        signal_tx: tokio::sync::mpsc::UnboundedSender<&'static str>,
        wire_tx: tokio::sync::mpsc::UnboundedSender<u8>,
        idle: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        if first == b'G' {
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(socket.read_u8().await?);
            }
            assert!(headers.starts_with(b"GET /metrics "));
            let busy = !idle.load(std::sync::atomic::Ordering::Acquire);
            signal_tx.send(if busy { "busy" } else { "idle" }).unwrap();
            let body = wedge_gauge_body(!busy);
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await?;
            socket.shutdown().await?;
            return Ok(());
        }
        let (headers, body_bytes) = read_http_request(&mut socket).await?;
        let _request = read_chat_body(headers, body_bytes)?;
        wire_tx.send(b'i').unwrap();
        let raw = wedge_answer_body();
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{raw}",
            raw.len()
        );
        socket.write_all(response.as_bytes()).await?;
        socket.shutdown().await?;
        Ok(())
    }

    /// The production-shaped wedge: six unknown-outcome debts against an
    /// admission limit of 3, with the engine's own doubly-labelled gauges and
    /// no queued submission — the state a persistent armed request without a
    /// send id leaves behind. The debts are repaid only by the engine's
    /// paired-zero evidence, the six original identities are never re-sent,
    /// and one new request then completes in the freed domain.
    ///
    /// An admission failure re-queues its submission inside the broker, so a
    /// persistent armed request with no send id cannot by itself prove the
    /// production queue was empty; this fixture chooses that state explicitly.
    #[test]
    fn six_unknown_debts_are_repaid_by_engine_idle_evidence_without_a_queue() -> Result<()> {
        use super::super::broker::Broker;

        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let address = listener.local_addr()?;
            let (signal_tx, mut signals) = tokio::sync::mpsc::unbounded_channel::<&'static str>();
            let (wire_tx, mut wire_rx) = tokio::sync::mpsc::unbounded_channel::<u8>();
            let (_stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
            let idle = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let fixture_idle = Arc::clone(&idle);
            let server = tokio::spawn(wedge_fixture(listener, signal_tx, wire_tx, fixture_idle, stop_rx));
            let _ = &server;
            let provider = crate::local_provider::LocalModelProvider::new(
                format!("http://{address}"), "fixture".into(),
            ).with_request_timeout_ms(1_000)?;
            let binding = provider.binding();
            let (broker, handle) = Broker::with_local_provider(provider, 3)?;
            let mut originals = Vec::new();
            for _ in 0..6 {
                let (request, _result_rx) = new_request(EntityId::new(), &binding);
                let receipt = TestReceipt::new(&request);
                handle.register_recovered(receipt)?;
                originals.push(request.request_id);
            }
            assert_eq!(handle.active_count(), 6, "six unknown charges are restored");
            assert_eq!(handle.domain().compute_budget().unknown_charged, 6);
            let run = tokio::spawn(broker.run());

            // The wedge: the debts hold the domain and the engine is busy, so
            // nothing is released and no admission succeeds.
            // One bounded cycle before any submission exists: the restored
            // debt is probed on its own domain, so the busy engine is read
            // even with an empty queue. The window is bounded so an
            // implementation that never probes here stays observable instead
            // of hanging the comparison.
            let _probe = tokio::time::timeout(Duration::from_secs(6), signals.recv()).await.ok().flatten();
            assert_eq!(handle.active_count(), 6, "a busy engine may not release the debts");

            // Still no queued submission: the engine reports no in-flight
            // compute and the evidence repays every charge.
            idle.store(true, std::sync::atomic::Ordering::Release);
            let repaid = tokio::time::timeout(Duration::from_secs(10), async {
                while handle.active_count() != 0 || handle.domain().compute_budget().unknown_charged != 0 {
                    // Re-check on a short cadence: a repaid debt stops the
                    // probe cycle, so the last sample never has a successor.
                    let _ = tokio::time::timeout(Duration::from_millis(100), signals.recv()).await;
                }
            }).await.is_ok();
            assert!(repaid, "engine idle evidence must repay the debts without any queued work");

            // The freed domain admits a new request; the six original
            // identities were never re-sent: exactly one inference wire.
            let (queued, queued_rx) = new_request(EntityId::new(), &binding);
            handle.submit(queued)?;
            let result = tokio::time::timeout(Duration::from_secs(10), queued_rx)
                .await
                .expect("the repaid domain must admit the next request")
                .map_err(|_| anyhow::anyhow!("receiver dropped"))?;
            assert_eq!(result.status, InferenceStatus::Success);
            assert_eq!(handle.active_count(), 0, "repaid debts and the terminal charge are gone");
            assert_eq!(handle.domain().compute_budget().unknown_charged, 0);

            // The six original identities were never re-sent: exactly one
            // inference wire reached the engine.
            assert_eq!(wire_rx.recv().await, Some(b'i'));
            assert!(wire_rx.try_recv().is_err(), "an unknown debt must never be re-sent");
            assert_eq!(originals.len(), 6);

            handle.request_stop();
            tokio::time::timeout(Duration::from_secs(5), run).await?.map_err(|_| anyhow::anyhow!("broker run failed"))?;
            Ok(())
        })
    }
}
