//! Inference broker — fair asynchronous dispatch over explicitly bound physical
//! resource domains.
//!
//! Every controlled call — the subject, a child, memory work, compaction,
//! diagnostics — enters this broker. The provider is resolved from the open
//! registry against the *sealed* binding, so a request keeps the transport,
//! model and credential identity it was sent with. A provider that changed
//! after the seal cannot silently reinterpret the request.
//!
//! Compute permits and context residency are separate resources: the compute
//! budget belongs to the physical domain, the residency pool is described in
//! [`crate::kv`]. A request whose remote outcome is unknown keeps its
//! capacity and is quarantined as debt until it is reconciled.
use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};
use shenko_types::error::{ErrorScope, ProtocolError, RetryStrategy};
use shenko_types::ids::EntityId;
use tokio::sync::{Notify, mpsc};
use tracing::{info, warn};

use crate::admission::{AdmissionController, AdmissionGuard, CapacityPool, CapacitySnapshot};
use crate::capability::{
    BackendCapabilitySnapshot, CapabilityRequirement, CapabilityVerdict,
    ProviderCapabilityDeclaration,
};
use crate::error_sink::{ErrorSinkCell, RuntimeErrorSink, new_error_sink_cell, report_for};
use crate::execution::{ExecutionContext, execute_request, now_ms};
use crate::kv::{
    AllocationPlan, AutomaticKvPolicy, KvAllocator, KvCapabilities, KvError, KvPoolState,
    ResidencyIdentity,
};
use crate::registry::{ProviderRegistry, ProviderRuntime, TokenCount};
use crate::request::{
    BrokeredCall, InferenceRequest, InferenceResponse, InferenceResult,
    ProviderBinding, ProviderCapabilities, ProviderVisionCaps, RequestPurpose, TerminationKind,
};
use crate::resource::{CapacitySnapshot as DomainCapacity, ResourceDomain, ResourceDomainIdentity, ResourceDomainRegistry};
use crate::stream::{BoundedStreamPublisher, PublicStreamSink, StreamIdentity, StreamJournalSink};

#[derive(Deserialize)]
struct ModelMetadata {
    id: String,
    max_model_len: Option<u32>,
    max_context_tokens: Option<u32>,
    max_input_tokens: Option<u32>,
    context_length: Option<u32>,
    max_image_context: Option<u32>,
    patch_px: Option<u32>,
    max_images_per_request: Option<u32>,
    video_clip_frames: Option<u32>,
    meta: Option<ServedModelMetadata>,
}

#[derive(Deserialize)]
struct ServedModelMetadata {
    /// llama.cpp reports the actual per-sequence serving limit here.
    /// `n_ctx_train` is deliberately not a fallback: training capacity does
    /// not establish how much context this running endpoint serves.
    n_ctx: Option<u32>,
}

#[derive(Deserialize)]
struct ModelMetadataList {
    data: Vec<ModelMetadata>,
    has_more: Option<bool>,
}

/// An advertised metadata response is structurally invalid, or the bound
/// model's limits are invalid or contradictory. Callers may continue without
/// an observation, but must not hide a rejected response as an optional probe
/// failure and admit the model as unknown/unbounded.
#[derive(Debug, thiserror::Error)]
#[error("invalid model metadata: {0}")]
pub struct InvalidModelMetadata(String);

impl ProviderCapabilities {
    fn from_metadata(binding: ProviderBinding, metadata: ModelMetadata) -> Result<Self> {
        ensure!(metadata.id == binding.model(), "metadata model id differs from bound model");
        // `max_tokens` is deliberately absent: Anthropic defines that as the
        // output-parameter ceiling, not the input context window.
        let limits = [metadata.max_model_len, metadata.max_context_tokens,
            metadata.max_input_tokens, metadata.context_length,
            metadata.meta.and_then(|meta| meta.n_ctx)]
            .into_iter().flatten().collect::<Vec<_>>();
        ensure!(limits.iter().all(|limit| *limit > 0), "model metadata has an invalid context limit");
        ensure!(limits.iter().all(|limit| Some(*limit) == limits.first().copied()),
            "model metadata reports conflicting context limits");
        if let Some(limit) = metadata.max_image_context {
            ensure!(limit > 0, "model metadata has an invalid image context limit");
        }
        if let Some(patch) = metadata.patch_px {
            ensure!(patch > 0, "model metadata has an invalid vision patch size");
        }
        if let Some(max_images) = metadata.max_images_per_request {
            ensure!(max_images > 0, "model metadata has an invalid max_images_per_request");
        }
        let vision = match (metadata.max_image_context, metadata.patch_px) {
            (Some(max_image_context), Some(patch_px)) => Some(ProviderVisionCaps {
                max_image_context,
                patch_px,
                max_images_per_request: metadata.max_images_per_request,
                video_clip_frames: metadata.video_clip_frames.filter(|frames| *frames > 0),
            }),
            _ => None,
        };
        Ok(Self { binding, max_context_tokens: limits.first().copied(), vision })
    }
}

/// The ledger owner of a request, independent of the caller waiting for it.
/// It admits no effects itself: T1 must already exist before submission. Late
/// completion is still recorded when a managed child was stopped/cancelled.
pub trait InferenceReceiptSink: InferenceRecoverySource {
    /// One atomic decision at the actual send boundary, synchronized with
    /// durable cancellation and authority changes. `Send` means the caller
    /// irrevocably owns the single armed dispatch; `Fenced` means authority
    /// was verifiably lost before any send; `Unknown` means a dispatch may
    /// already have committed (e.g. an in-flight original or restart), so the
    /// request must stay recoverable and must never be marked never-sent.
    fn may_dispatch(&self) -> Result<DispatchFence>;
    fn record(&self, result: &InferenceResult) -> Result<()>;
}

/// Durable send-boundary verdict; distinct outcomes cannot silently swap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchFence {
    /// This submission won the atomic transition and may send exactly once.
    Send,
    /// The authority check failed before any send committed.
    Fenced,
    /// A prior dispatch may already have committed; outcome is recoverable debt.
    Unknown,
}

/// Trusted runtime adapter to the original durable ledger, not model input or
/// a callback's assertion of success. A reader must validate the final E1 CAS,
/// operation/attempt identities and immutable request before returning evidence.
/// There is deliberately no raw-id, bool or caller-result release API.
pub trait InferenceRecoverySource: Send + Sync + 'static {
    fn request_id(&self) -> EntityId;
    fn binding(&self) -> &ProviderBinding;
    fn payload(&self) -> &crate::request::InferencePayload;
    fn read_terminal_result(&self) -> Result<Option<InferenceResult>>;
}

/// The streaming sinks of one request.
pub(crate) struct StreamSubmission {
    pub(crate) identity: StreamIdentity,
    pub(crate) journal: Option<Arc<dyn StreamJournalSink>>,
    pub(crate) public: Option<Arc<dyn PublicStreamSink>>,
}

struct Submission {
    request: InferenceRequest,
    receipt_sink: Option<Arc<dyn InferenceReceiptSink>>,
    purpose: RequestPurpose,
    stream: Option<StreamSubmission>,
    resources: RequestResources,
}

/// One provider/model pair this broker can really run.
#[derive(Debug, Clone, PartialEq)]
pub struct AvailableProvider {
    /// The model this entry serves.
    pub model: String,
    /// The profile that describes the binding.
    pub profile_id: String,
    pub backend_family: crate::profile::BackendFamily,
    pub transport: crate::profile::TransportKind,
    /// The endpoint the binding reaches. It never carries credentials.
    pub endpoint_origin: String,
    /// The physical resource domain this binding belongs to.
    pub resource_domain_id: String,
    /// Whether this binding is the local OpenAI-compatible transport.
    pub local: bool,
    /// The binding itself.
    pub binding: ProviderBinding,
}

#[derive(Clone)]
struct RequestResources {
    domain: Arc<ResourceDomain>,
    kv: Arc<KvAllocator>,
}

struct AccountedRequest {
    /// The original physical owner survives routing changes and reconciliation
    /// through a different caller's handle.
    resources: RequestResources,
    charge: RequestCharge,
}

enum RequestCharge {
    Worker,
    Unknown(Option<AdmissionGuard>),
    /// The outcome stays unknown, but the request no longer holds the engine:
    /// its own figures say so, or it has none and was waited for long enough.
    EngineIdle(Vec<String>),
}

/// One engine idle observation, delivered back off the dispatch loop for
/// settlement. The pinned reader travels with it so the settle step can
/// refuse a stale observation after the reader was retired meanwhile.
struct IdleObservation {
    request_id: EntityId,
    source: Arc<dyn InferenceRecoverySource>,
    samples: Vec<String>,
}

type Accounting = Arc<Mutex<HashMap<EntityId, AccountedRequest>>>;
type RecoverySources = Arc<Mutex<HashMap<EntityId, Arc<dyn InferenceRecoverySource>>>>;

type Debts = Vec<(EntityId, Arc<dyn InferenceRecoverySource>)>;

/// The pending load probes of one check: the runtime(s) that answer a distinct
/// endpoint set, and the debts there by model.
type LoadProbeGroups = HashMap<String, (Vec<Arc<dyn crate::registry::ProviderRuntime>>, HashMap<String, Debts>)>;

/// The debts that ended for certain. An engine that runs N requests can run at
/// most N of these; which ones does not matter, only how many stay charged.
/// Each model is bounded by its own requests, and all together by the engine's.
fn ended_debts(observed: Vec<(crate::capability::EngineLoad, Debts)>) -> Vec<IdleObservation> {
    let mut may_run = observed.iter().map(|(load, _)| load.engine_in_flight).max().unwrap_or(0);
    let mut ended = Vec::new();
    for (load, debts) in observed {
        let kept = may_run.min(load.in_flight).min(debts.len() as u64);
        may_run -= kept;
        ended.extend(debts.into_iter().skip(kept as usize).map(|(request_id, source)| {
            IdleObservation { request_id, source, samples: load.samples.clone() }
        }));
    }
    ended
}

/// Since when an engine has told nothing about the load a debt stands for.
type Unread = Arc<Mutex<HashMap<EntityId, tokio::time::Instant>>>;

/// The debts of an engine that gives no reading, once that has lasted longer
/// than this process waits for a silent stream. Not every engine reports its
/// load, and a hosted one never does. The connection of these requests is gone,
/// so nobody can still receive their answer; holding the slot forever would
/// silence the subject for good.
fn outwaited(unread: &Unread, debts: Debts) -> Option<(crate::capability::EngineLoad, Debts)> {
    let patience = crate::compat::stream_idle_window(None);
    let mut unread = unread.lock().ok()?;
    let now = tokio::time::Instant::now();
    let old: Debts = debts
        .into_iter()
        .filter(|(id, _)| now.duration_since(*unread.entry(*id).or_insert(now)) >= patience)
        .collect();
    let sample = format!("the engine gave no load reading for {} s after the connection was gone", patience.as_secs());
    (!old.is_empty()).then(|| (crate::capability::EngineLoad { in_flight: 0, engine_in_flight: 0, samples: vec![sample] }, old))
}

type DomainKvAllocators = Arc<Mutex<HashMap<String, Arc<KvAllocator>>>>;

fn lock_broker_state<'a, T>(state: &'a Mutex<T>, name: &str) -> Result<MutexGuard<'a, T>> {
    state.lock().map_err(|_| {
        ProtocolError::new("BROKER_STATE_POISONED", ErrorScope::Request, RetryStrategy::NeverAutomatically)
            .with_details(serde_json::json!({ "state": name, "remote_debt_released": false }))
            .into()
    })
}

fn normalize_legacy_endpoint(url: &str) -> &str {
    url.trim_end_matches('/')
}

/// 仅用于对账的端点匹配。执行原请求仍须逐项匹配冻结的传输绑定。
fn same_compute_endpoint(installed: &ProviderBinding, original: &ProviderBinding) -> bool {
    if installed.same_transport(original) || same_physical_legacy_endpoint(installed, original) { return true; }
    match (installed, original) {
        (ProviderBinding::Profile { profile, .. }, ProviderBinding::Local { base_url, .. }) =>
            matches!(profile.backend_family, crate::profile::BackendFamily::Vllm | crate::profile::BackendFamily::OpenAiCompatible)
                && normalize_legacy_endpoint(&profile.endpoint_origin) == normalize_legacy_endpoint(base_url),
        _ => false,
    }
}

/// Physical-endpoint identity for legacy (non-profile) bindings during
/// unknown-debt accounting recovery. Keeps `same_transport()` and `for_binding()`
/// strict while allowing historical `Local`/`Anthropic` seals whose
/// `default_max_tokens`, `request_timeout_ms`, `serializer_revision`, or `model`
/// changed across an upgrade to resolve their physical resource domain.
fn same_physical_legacy_endpoint(installed: &ProviderBinding, historical: &ProviderBinding) -> bool {
    match (installed, historical) {
        (
            ProviderBinding::Local {
                base_url: installed_url,
                allow_invalid_certs: installed_certs,
                ..
            },
            ProviderBinding::Local {
                base_url: historical_url,
                allow_invalid_certs: historical_certs,
                ..
            },
        ) => {
            normalize_legacy_endpoint(installed_url) == normalize_legacy_endpoint(historical_url)
                && installed_certs == historical_certs
        }
        (
            ProviderBinding::Anthropic {
                base_url: installed_url,
                ..
            },
            ProviderBinding::Anthropic {
                base_url: historical_url,
                ..
            },
        ) => normalize_legacy_endpoint(installed_url) == normalize_legacy_endpoint(historical_url),
        _ => false,
    }
}

#[derive(Clone)]
pub struct BrokerHandle {
    tx: mpsc::UnboundedSender<Submission>,
    binding: ProviderBinding,
    /// The compute budget of this handle's physical domain.
    /// Kept for reading charge counters; dispatch never decides through this
    /// handle — the domain's own `try_admit` is the single budget owner.
    pub(crate) admission: AdmissionController,
    domain: Arc<ResourceDomain>,
    domains: Arc<ResourceDomainRegistry>,
    registry: Arc<ProviderRegistry>,
    accounting: Accounting,
    recovery_sources: RecoverySources,
    accounting_changed: Arc<Notify>,
    kv: Arc<KvAllocator>,
    domain_kv: DomainKvAllocators,
    error_sink: ErrorSinkCell,
    health_observer: crate::health::HealthObserverCell,
    ended_inferences: crate::ended::EndedInferencesCell,
    handoff_closed: Arc<std::sync::atomic::AtomicBool>,
    stop: tokio_util::sync::CancellationToken,
}

impl BrokerHandle {
    /// Close local admission and ask owned provider observations to end.
    /// The runner must still be joined. Unknown remote occupancy is retained,
    /// and a provider with an uninterruptible worker may delay that join.
    pub fn request_stop(&self) {
        // 停机令牌同时关闭准入，避免先关闭交接门再发布停机原因的窗口。
        self.stop.cancel();
    }

    /// 只表示显式停机。交接暂停和接收端意外退出都不会设置这个标记。
    pub fn stop_requested(&self) -> bool {
        self.stop.is_cancelled()
    }

    /// 当前队列能否接收新请求。实际提交仍在 accounting 锁内核对关闭和重复身份。
    pub fn accepts_submissions(&self) -> bool {
        !self.tx.is_closed() && !self.handoff_closed.load(std::sync::atomic::Ordering::Acquire)
            && !self.stop_requested()
    }

    pub fn binding(&self) -> &ProviderBinding {
        &self.binding
    }

    /// Live capacity diagnostics for every physical domain this broker owns.
    pub fn capacity_diagnostics(&self) -> Vec<crate::resource::DomainCapacityDiagnostic> {
        self.domains.capacity_diagnostics()
    }

    pub fn set_health_observer(&self, observer: Arc<dyn crate::health::InferenceHealthObserver>) {
        *self.health_observer.write() = Some(observer);
    }

    /// Install this before the old requests are restored.
    pub fn set_ended_inferences(&self, ended: Arc<dyn crate::ended::EndedInferences>) {
        *self.ended_inferences.write() = Some(ended);
    }

    /// Probe this handle's exact binding, independently of the dispatch loop.
    /// It issues only provider metadata reads and admits no model generation.
    pub async fn probe_binding(&self, scope: crate::ProbeScope) -> Result<crate::health::BindingProbe> {
        let Some(runtime) = self.registry.runtime_for(&self.binding) else {
            return Ok(crate::health::BindingProbe {
                binding: self.binding.clone(), observed_at: chrono::Utc::now(),
                usability: crate::health::BindingUsability::Unavailable,
                reason: "no installed runtime can serve this exact configured binding".into(),
                capabilities: None,
                declaration: ProviderCapabilityDeclaration::UNDECLARED,
                snapshot: None,
            });
        };
        let declared = runtime.declaration();
        let snapshot = runtime.probe_scope(scope).await?;
        Ok(crate::health::classify_probe(self.binding.clone(), declared, snapshot))
    }

    /// Same physical scheduling domain and configured transport, distinct
    /// exact model binding. Existence/availability is decided by the provider,
    /// not by this selector or an invented model-capability table.
    pub fn for_model(&self, model: &str) -> Result<Self> {
        Ok(Self { binding: self.binding.with_model(model)?, ..self.clone() })
    }

    /// Use one complete already-frozen provider binding on the same queue.
    /// This selects neither a model by name nor replacement credentials. The
    /// installed runtime must still match, and its physical domain owns both
    /// compute admission and residency accounting.
    pub fn for_binding(&self, binding: &ProviderBinding) -> Result<Self> {
        binding.validate_endpoint()?;
        ensure!(self.registry.runtime_for(binding).is_some(),
            "MODEL_PROVIDER_BINDING_UNAVAILABLE: no installed runtime matches the frozen binding");
        let resources = self.resources_for_binding(binding)?;
        Ok(Self {
            binding: binding.clone(), admission: resources.domain.admission().clone(),
            domain: resources.domain, kv: resources.kv, ..self.clone()
        })
    }

    fn resources_for_binding(&self, binding: &ProviderBinding) -> Result<RequestResources> {
        let domain = if self.binding.same_transport(binding) {
            Arc::clone(&self.domain)
        } else if let Some(profile) = binding.profile() {
            self.domains.resolve(profile)?
        } else if let Some(runtime) = self.registry.runtime_for(binding) {
            self.domains.resolve(runtime.profile())?
        } else if same_compute_endpoint(&self.binding, binding) {
            Arc::clone(&self.domain)
        } else if let Some(runtime) = self
            .registry
            .installed_bindings()
            .into_iter()
            .find(|installed| same_compute_endpoint(installed, binding))
            .and_then(|installed| self.registry.runtime_for(&installed))
        {
            self.domains.resolve(runtime.profile())?
        } else {
            let origin = match binding {
                ProviderBinding::Local { base_url, .. } | ProviderBinding::Anthropic { base_url, .. } => base_url,
                _ => anyhow::bail!("original legacy binding has no resource-domain mapping"),
            };
            self.domains.domain_for_alias(origin)
                .ok_or_else(|| anyhow!("original legacy binding has no resource-domain mapping"))?
        };
        let mut allocators = lock_broker_state(&self.domain_kv, "domain_kv")?;
        let kv = Arc::clone(allocators.entry(domain.identity().domain_id).or_insert_with(||
            Arc::new(KvAllocator::new(Box::new(AutomaticKvPolicy::default()), KvCapabilities::default()))));
        Ok(RequestResources { domain, kv })
    }

    /// The physical domain this handle dispatches into.
    pub fn domain(&self) -> &Arc<ResourceDomain> {
        &self.domain
    }

    /// The domain registry: the deployment's binding of endpoints, aliases and
    /// engines to physical resource domains.
    pub fn domains(&self) -> &Arc<ResourceDomainRegistry> {
        &self.domains
    }

    /// The provider bindings this broker can really run. Availability is
    /// decided by what is installed, never by a catalog of model names.
    pub fn installed_bindings(&self) -> Vec<ProviderBinding> {
        self.registry.installed_bindings()
    }

    /// The installed provider profiles.
    pub fn profiles(&self) -> Vec<crate::profile::ProviderProfile> {
        self.registry.profiles()
    }

    /// Installed profile inventory, without runtime availability or reachability
    /// checks. Profile enumeration and binding lookup are separate reads, so
    /// replacement can also change the inventory during collection. Use
    /// `serves_model` for fresh eligibility on this handle's exact transport.
    pub fn available_providers(&self) -> Vec<AvailableProvider> {
        self.registry
            .profiles()
            .into_iter()
            .map(|profile| {
                let binding = self.registry.primary_binding_for(&profile).unwrap_or_else(|| profile.binding());
                AvailableProvider {
                    model: profile.model_id.clone(),
                    profile_id: profile.profile_id.clone(),
                    backend_family: profile.backend_family.clone(),
                    transport: profile.transport,
                    endpoint_origin: profile.endpoint_origin.clone(),
                    resource_domain_id: profile.resource_domain_id.clone(),
                    local: matches!(binding, ProviderBinding::Local { .. }),
                    binding,
                }
            })
            .collect()
    }

    /// Fresh eligibility on this handle's exact installed profile and transport:
    /// the runtime must declare the model and currently report availability.
    /// This is not a probe or a reservation, and must not gate reconciliation
    /// of an original request. `for_model` and `runtime_for` retain their
    /// transport-compatible recovery semantics.
    pub fn serves_model(&self, model: &str) -> bool {
        self.registry.serves_model(&self.binding, model)
    }

    /// What this handle's binding declared about streaming, its cache surfaces
    /// and its quota observation surfaces.
    ///
    /// The installed implementation's claim is applied first and this domain's
    /// latest probe on top of it. A fact neither of them declared stays
    /// unknown; a model name, a backend family or a transport never supplies
    /// one. The same read feeds routing and diagnostics, so a surface is never
    /// advertised to one and withheld from the other.
    pub fn capability_declaration(&self) -> ProviderCapabilityDeclaration {
        let declared = self
            .registry
            .runtime_for(&self.binding)
            .map(|runtime| runtime.declaration())
            .unwrap_or(ProviderCapabilityDeclaration::UNDECLARED);
        ProviderCapabilityDeclaration::with_observation(
            &declared,
            &self.domain.probed_capability_declaration(),
        )
    }

    /// The routing read of one requirement.
    ///
    /// Only an actual declaration permits the action; an undeclared fact stays
    /// unknown and is never promoted to support.
    pub fn route_capability(&self, requirement: CapabilityRequirement) -> CapabilityVerdict {
        self.capability_declaration().verdict(requirement)
    }

    /// Ask the exact bound runtime to translate an explicit effort request.
    /// This is a local contract lookup, not a generation, metadata probe,
    /// reservation or permission to reinterpret an existing request seal.
    pub fn resolve_effort(&self, requested: &str)
        -> std::result::Result<crate::effort::ProviderEffort, crate::effort::EffortResolutionError>
    {
        self.registry.runtime_for(&self.binding)
            .ok_or(crate::effort::EffortResolutionError::ProviderUnavailable)?
            .resolve_effort(requested)
            .ok_or(crate::effort::EffortResolutionError::Unsupported)
    }

    /// Restore an original armed request before admitting any new inference.
    /// Repeated recovery and live requests cannot count the same identity twice.
    pub fn recover_unknown(&self, request_id: EntityId) -> Result<()> {
        let mut accounting = lock_broker_state(&self.accounting, "accounting")?;
        let entry = accounting.entry(request_id).or_insert_with(|| AccountedRequest {
            resources: RequestResources { domain: Arc::clone(&self.domain), kv: Arc::clone(&self.kv) },
            charge: RequestCharge::Unknown(Some(self.domain.recover_unknown())),
        });
        if matches!(entry.charge, RequestCharge::Unknown(_)) {
            entry.resources.domain.quarantine(request_id, now_ms(), "recovered without terminal evidence");
        }
        Ok(())
    }

    /// Register the original ledger reader while restoring a request. A known
    /// request keeps the reader installed by its original submit/restore; later
    /// callers cannot replace it with a bool or a fabricated result source.
    pub fn register_recovered(&self, source: Arc<dyn InferenceRecoverySource>) -> Result<()> {
        let id = source.request_id();
        {
            let accounting = lock_broker_state(&self.accounting, "accounting")?;
            let mut sources = lock_broker_state(&self.recovery_sources, "recovery_sources")?;
            if !sources.contains_key(&id) {
                ensure!(!accounting.contains_key(&id), "known request has no original recovery reader; preserve unknown charge");
                sources.insert(id, source);
            }
        }
        self.reconcile_recorded(id)
    }

    /// A request ID only wakes its already-pinned reader. It is never release
    /// evidence by itself, and this API accepts no caller-supplied result.
    pub fn reconcile_recorded(&self, request_id: EntityId) -> Result<()> {
        let source = lock_broker_state(&self.recovery_sources, "recovery_sources")?
            .get(&request_id).cloned().ok_or_else(|| anyhow!("request has no original durable recovery reader"))?;
        let result = source.read_terminal_result()?;
        if let Some(result) = &result {
            ensure!(result.request_id == source.request_id()
                && result.effective.matches_seal(source.binding(), source.payload())
                && result.termination.kind != TerminationKind::Unknown,
                "recovered inference lacks matching original terminal evidence");
        }
        let recovered_resources = if result.is_none() {
            let pinned = lock_broker_state(&self.accounting, "accounting")?
                .get(&request_id).map(|entry| entry.resources.clone());
            Some(match pinned {
                Some(resources) => resources,
                None => self.resources_for_binding(source.binding())?,
            })
        } else { None };
        let ledger = self.ended_inferences.read().clone();
        let ended = match ledger.filter(|_| result.is_none()) {
            Some(ledger) => ledger.evidence(request_id)?,
            None => None,
        };
        let mut accounting = lock_broker_state(&self.accounting, "accounting")?;
        let mut sources = lock_broker_state(&self.recovery_sources, "recovery_sources")?;
        // Reading the ledger must not hold the broker lock. A real terminal
        // completion may retire this reader while that read is in progress:
        // its stale None must not recreate debt after release, nor may an old
        // reader release a later registration using the same request key.
        if !sources.get(&request_id).is_some_and(|current| Arc::ptr_eq(current, &source)) {
            return Ok(());
        }
        let Some(result) = result else {
            let resources = recovered_resources
                .ok_or_else(|| anyhow!("unknown recovery has no resolved original domain"))?;
            accounting.entry(request_id).or_insert_with(|| {
                if let Some(samples) = ended {
                    return AccountedRequest { resources, charge: RequestCharge::EngineIdle(samples) };
                }
                let charge = resources.domain.recover_unknown();
                resources.domain.quarantine(request_id, now_ms(), "recovered without terminal evidence");
                AccountedRequest { resources, charge: RequestCharge::Unknown(Some(charge)) }
            });
            return Ok(());
        };
        if let std::collections::hash_map::Entry::Occupied(slot) = accounting.entry(request_id)
            && !matches!(slot.get().charge, RequestCharge::Worker)
        {
            let entry = slot.remove();
            if let RequestCharge::Unknown(Some(guard)) = entry.charge {
                if result.termination.kind == TerminationKind::NeverDispatched { guard.release_never_dispatched(); }
                else { guard.release_terminal(); }
            }
            entry.resources.domain.reconcile_debt(request_id);
            entry.resources.kv.release_unknown_read(&mut entry.resources.domain.kv_mut(), &request_id.to_string());
            self.accounting_changed.notify_one();
        }
        if !accounting.contains_key(&request_id) {
            sources.remove(&request_id);
        }
        Ok(())
    }

    pub fn active_count(&self) -> u64 {
        self.admission.active_count()
    }

    /// Close local submission at the accounting lock, then await every
    /// enqueued/running provider reader and its durable receipt write.
    /// Unknown remote outcomes stay charged; this is not remote termination.
    pub async fn quiesce_for_handoff(&self) -> Result<serde_json::Value> {
        {
            let accounting = lock_broker_state(&self.accounting, "accounting")?;
            self.handoff_closed.store(true, std::sync::atomic::Ordering::Release);
            drop(accounting);
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let snapshot = {
                let accounting = lock_broker_state(&self.accounting, "accounting")?;
                if accounting.values().any(|entry| matches!(entry.charge, RequestCharge::Worker)) { None } else {
                    let sources = lock_broker_state(&self.recovery_sources, "recovery_sources")?;
                    let requests = accounting.iter().map(|(id, entry)| {
                        let source = sources.get(id);
                        serde_json::json!({
                            "request_id": id, "state": "unknown", "charged": matches!(entry.charge, RequestCharge::Unknown(_)),
                            "idle_compute_evidence": match &entry.charge { RequestCharge::EngineIdle(samples) => Some(samples), _ => None },
                            "resource_domain": entry.resources.domain.identity(),
                            "binding": source.map(|source| source.binding()),
                            "sealed_payload": source.map(|source| source.payload()),
                            "reader_available": source.is_some(),
                        })
                    }).collect::<Vec<_>>();
                    Some(serde_json::json!({
                        "schema_version": 1, "local_admission_closed": true,
                        "local_provider_readers_drained": true,
                        "remote_termination_claimed": false,
                        "requests": requests,
                        "domains": self.domains.domains().iter()
                            .map(|domain| domain.handoff_snapshot()).collect::<Vec<_>>(),
                    }))
                }
            };
            if let Some(snapshot) = snapshot { return Ok(snapshot); }
            ensure!(tokio::time::Instant::now() < deadline,
                "BROKER_HANDOFF_INCOMPLETE: local provider/receipt readers remain; remote debt not released");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    pub fn resume_after_handoff_abort(&self) -> Result<()> {
        let accounting = lock_broker_state(&self.accounting, "accounting")?;
        self.handoff_closed.store(false, std::sync::atomic::Ordering::Release);
        drop(accounting);
        self.accounting_changed.notify_one();
        Ok(())
    }

    pub fn capacity(&self) -> CapacitySnapshot {
        self.admission.capacity()
    }

    /// The capacity that is actually available now: the same figure the
    /// dispatch path enforces — configured budget minus held charges and
    /// enforceable external reservations of this domain.
    pub fn effective_capacity(&self) -> DomainCapacity {
        self.domain.effective_compute_capacity()
    }

    /// The residency pool of this domain.
    pub fn kv_snapshot(&self) -> KvPoolState {
        self.domain.kv().clone()
    }

    /// The residency controls the pool currently relies on. An option that is
    /// false was never demonstrated by this backend; a sealed request naming it
    /// carries no residency claim.
    pub fn kv_capabilities(&self) -> KvCapabilities {
        self.kv.capabilities()
    }

    /// Recompute the main/children share of the residency pool.
    pub fn rebalance_kv(&self) -> Result<AllocationPlan, KvError> {
        let mut pool = self.domain.kv_mut();
        self.kv.rebalance(&mut pool)
    }

    /// Conditionally adopt typed KV automatic-planning preferences on this
    /// handle's actual physical owner. Does not change compute scheduling, C,
    /// K, running readers, reservations, or original unknown-outcome custody.
    pub fn compare_and_apply_kv_preferences(
        &self,
        expected_domain: &crate::resource::ResourceDomainIdentity,
        expected_revision: u64,
        preferences: crate::kv::AutomaticAllocationPreferences,
    ) -> Result<crate::resource::KvAllocationSnapshot, crate::kv::AllocationPreferenceError> {
        self.domain.compare_and_apply_kv_preferences(
            &self.kv, expected_domain, expected_revision, preferences,
        )
    }

    /// Read accepted preferences and the last plan actually consumed under
    /// the same domain/pool locks; reading never causes a planning decision.
    pub fn kv_allocation_snapshot(&self) -> crate::resource::KvAllocationSnapshot {
        self.domain.kv_allocation_snapshot()
    }

    pub fn submit(&self, req: InferenceRequest) -> Result<()> {
        let purpose = RequestPurpose::from_priority(req.priority);
        self.submit_inner(req, None, purpose, None)
    }

    /// Install the durable runtime error journal of the owning subject.
    ///
    /// The broker journals the errors it cannot continue from, or that force a
    /// degradation, against the agent and conversation of the actual request.
    /// The write is fail-soft and never replaces the error it reports.
    pub fn set_runtime_error_sink(&self, sink: Arc<dyn RuntimeErrorSink>) {
        let previous = match self.error_sink.lock() {
            Ok(mut guard) => guard.replace(sink),
            Err(error) => {
                warn!(%error, "runtime error sink could not be installed");
                return;
            }
        };
        // A replaced plugin may own destructors; retire it after unlocking.
        drop(previous);
    }

    pub fn submit_recorded(&self, req: InferenceRequest, sink: Arc<dyn InferenceReceiptSink>) -> Result<()> {
        let purpose = RequestPurpose::from_priority(req.priority);
        self.submit_inner(req, Some(sink), purpose, None)
    }

    /// Submit a controlled call with its declared purpose.
    pub fn submit_purpose(&self, call: BrokeredCall) -> Result<()> {
        self.submit_inner(call.request, None, call.purpose, None)
    }

    /// Submit a controlled call with its declared purpose and a durable
    /// receipt owner.
    pub fn submit_recorded_purpose(
        &self,
        call: BrokeredCall,
        sink: Arc<dyn InferenceReceiptSink>,
    ) -> Result<()> {
        self.submit_inner(call.request, Some(sink), call.purpose, None)
    }

    /// Submit a streamed controlled call.
    ///
    /// The stream starts at the provider. Without a durable journal the call
    /// is refused instead of dropping content silently; the public sink is
    /// optional, the durable one is not.
    pub fn submit_stream(
        &self,
        call: BrokeredCall,
        identity: StreamIdentity,
        journal: Option<Arc<dyn StreamJournalSink>>,
        public: Option<Arc<dyn PublicStreamSink>>,
    ) -> Result<()> {
        ensure!(
            journal.is_some(),
            "streamed inference needs a durable journal sink; content is never dropped silently"
        );
        self.submit_inner(
            call.request,
            None,
            call.purpose,
            Some(StreamSubmission { identity, journal, public }),
        )
    }

    /// Submit a streamed controlled call whose result the caller awaits.
    ///
    /// Same contract as [`BrokerHandle::submit_stream`], plus the receipt
    /// owner: the caller receives the terminal result exactly like a
    /// non-streamed call, so the sealed request, the committed decision and
    /// the streamed surface stay one dispatch. The stream is an additional
    /// ordered surface, never a replacement for the result.
    pub fn submit_stream_recorded(
        &self,
        req: InferenceRequest,
        identity: StreamIdentity,
        journal: Option<Arc<dyn StreamJournalSink>>,
        public: Option<Arc<dyn PublicStreamSink>>,
        sink: Arc<dyn InferenceReceiptSink>,
    ) -> Result<()> {
        ensure!(
            journal.is_some(),
            "streamed inference needs a durable journal sink; content is never dropped silently"
        );
        let purpose = RequestPurpose::from_priority(req.priority);
        self.submit_inner(
            req,
            Some(sink),
            purpose,
            Some(StreamSubmission { identity, journal, public }),
        )
    }

    fn submit_inner(
        &self,
        req: InferenceRequest,
        receipt_sink: Option<Arc<dyn InferenceReceiptSink>>,
        purpose: RequestPurpose,
        stream: Option<StreamSubmission>,
    ) -> Result<()> {
        anyhow::ensure!(
            req.provider_binding == self.binding,
            "MODEL_PROVIDER_BINDING_MISMATCH: request not admitted; seal a new revision"
        );
        ensure!(
            self.registry.runtime_for(&req.provider_binding).is_some(),
            "no installed provider runtime can serve this binding"
        );
        let id = req.request_id;
        if let Some(sink) = &receipt_sink {
            ensure!(sink.request_id() == id && sink.binding() == &req.provider_binding
                && sink.payload() == &req.payload, "receipt owner differs from submitted request seal");
        }
        let mut accounting = lock_broker_state(&self.accounting, "accounting")?;
        ensure!(!accounting.contains_key(&id), "broker request already submitted or uncertain; reconcile original identity");
        // Keep both maps locked through enqueue and its rollback: a failed
        // send must not need another fallible lock to undo local admission.
        let mut sources = lock_broker_state(&self.recovery_sources, "recovery_sources")?;
        ensure!(!sources.contains_key(&id), "request already has an original receipt owner");
        if self.handoff_closed.load(std::sync::atomic::Ordering::Acquire) || self.stop_requested() {
            return Err(ProtocolError::new("BROKER_HANDOFF_CLOSED", ErrorScope::Request, RetryStrategy::AfterReconcile)
                .with_details(serde_json::json!({"request_id": id, "enqueued": false})).into());
        }
        if let Some(sink) = &receipt_sink {
            let source: Arc<dyn InferenceRecoverySource> = sink.clone();
            sources.insert(id, source);
        }
        let resources = RequestResources { domain: Arc::clone(&self.domain), kv: Arc::clone(&self.kv) };
        accounting.insert(id, AccountedRequest { resources: resources.clone(), charge: RequestCharge::Worker });
        if let Err(failed) = self.tx.send(Submission { request: req, receipt_sink, purpose, stream, resources }) {
            accounting.remove(&id);
            let source = sources.remove(&id);
            drop(sources);
            drop(accounting);
            drop(source);
            drop(failed);
            return Err(ProtocolError::new("BROKER_ADMISSION_CLOSED", ErrorScope::Request, RetryStrategy::AfterReconcile)
                .with_details(serde_json::json!({ "request_id": id, "enqueued": false }))
                .into());
        }
        Ok(())
    }
}

/// FIFO lanes with explicit round-robin across urgency, main/child and child
/// priorities. Urgent work can go first but cannot indefinitely starve ordinary
/// work; ordinary main/child turns alternate whenever both sides are ready.
struct FairQueue {
    lanes: [VecDeque<Submission>; 4],
    main_next: bool,
    normal_child_next: bool,
    last_was_urgent: bool,
}

impl Default for FairQueue {
    fn default() -> Self {
        Self {
            lanes: std::array::from_fn(|_| VecDeque::new()),
            main_next: true,
            normal_child_next: true,
            last_was_urgent: false,
        }
    }
}

impl FairQueue {
    fn push(&mut self, req: Submission) {
        self.lanes[req.request.priority as usize].push_back(req);
    }

    fn is_empty(&self) -> bool {
        self.lanes.iter().all(VecDeque::is_empty)
    }

    fn len(&self) -> usize {
        self.lanes.iter().map(VecDeque::len).sum()
    }

    /// Each distinct blocked domain can wake the one shared dispatcher when
    /// its external reservation changes. No polling interval or second queue.
    async fn capacity_changed(&self) {
        let mut domains = HashMap::new();
        for submission in self.lanes.iter().flatten() {
            domains.entry(submission.resources.domain.identity().domain_id)
                .or_insert_with(|| Arc::clone(&submission.resources.domain));
        }
        let domains = domains.into_values().collect::<Vec<_>>();
        let mut notifications = domains.iter()
            .map(|domain| Box::pin(domain.budget_changed().notified())).collect::<Vec<_>>();
        std::future::poll_fn(|context| {
            for notification in &mut notifications {
                if std::future::Future::poll(notification.as_mut(), context).is_ready() {
                    return std::task::Poll::Ready(());
                }
            }
            std::task::Poll::Pending
        }).await
    }

    fn pop(&mut self) -> Option<Submission> {
        let urgent_ready = !self.lanes[3].is_empty();
        let main_ready = !self.lanes[2].is_empty();
        let normal_ready = !self.lanes[1].is_empty();
        let low_ready = !self.lanes[0].is_empty();
        let ordinary_ready = main_ready || normal_ready || low_ready;

        if urgent_ready && (!self.last_was_urgent || !ordinary_ready) {
            self.last_was_urgent = true;
            return self.lanes[3].pop_front();
        }
        self.last_was_urgent = false;
        if !ordinary_ready {
            return None;
        }

        let use_main = match (main_ready, normal_ready || low_ready) {
            (true, true) => self.main_next,
            (true, false) => true,
            (false, true) => false,
            (false, false) => return None,
        };
        self.main_next = !use_main;
        if use_main {
            return self.lanes[2].pop_front();
        }

        let use_normal = match (normal_ready, low_ready) {
            (true, true) => self.normal_child_next,
            (true, false) => true,
            (false, true) => false,
            (false, false) => return None,
        };
        self.normal_child_next = !use_normal;
        self.lanes[usize::from(use_normal)].pop_front()
    }
}

struct CompletedRequest {
    request: InferenceRequest,
    receipt_sink: Option<Arc<dyn InferenceReceiptSink>>,
    result: InferenceResult,
    guard: Option<AdmissionGuard>,
    resources: RequestResources,
    /// Whether execution submitted a specific cause to the fail-soft reporter.
    /// This does not acknowledge a durable journal write.
    cause_report_attempted: bool,
}

pub struct Broker {
    rx: mpsc::UnboundedReceiver<Submission>,
    idle_samples: mpsc::UnboundedSender<IdleObservation>,
    idle_observations: mpsc::UnboundedReceiver<IdleObservation>,
    domain: Arc<ResourceDomain>,
    domains: Arc<ResourceDomainRegistry>,
    registry: Arc<ProviderRegistry>,
    accounting: Accounting,
    recovery_sources: RecoverySources,
    accounting_changed: Arc<Notify>,
    kv: Arc<KvAllocator>,
    error_sink: ErrorSinkCell,
    health_observer: crate::health::HealthObserverCell,
    ended_inferences: crate::ended::EndedInferencesCell,
    explicit_kv_capacity_tokens: bool,
    configured_kv_block_size: Option<u64>,
    stop: tokio_util::sync::CancellationToken,
}

impl Broker {
    /// The exact registry served by this broker, including its prepared source.
    pub fn registry(&self) -> &Arc<ProviderRegistry> {
        &self.registry
    }

    pub fn new() -> Result<(Self, BrokerHandle)> {
        Self::configured_runtime(None)
    }

    /// 安装的端点与启动默认端点使用同一套调度预算和队列。
    pub fn configured_runtime(runtime: Option<Arc<dyn ProviderRuntime>>) -> Result<(Self, BrokerHandle)> {
        let admission = match std::env::var("SHENKO_BROKER_MAX_CONCURRENT") {
            Ok(raw) => parse_broker_max_concurrent(Some(&raw))?,
            Err(std::env::VarError::NotPresent) => parse_broker_max_concurrent(None)?,
            Err(_) => anyhow::bail!("SHENKO_BROKER_MAX_CONCURRENT must be valid UTF-8"),
        };
        let kv_capacity_tokens = match std::env::var("SHENKO_BROKER_KV_CAPACITY_TOKENS") {
            Ok(raw) => parse_broker_kv_capacity_tokens(Some(&raw))?,
            Err(std::env::VarError::NotPresent) => parse_broker_kv_capacity_tokens(None)?,
            Err(_) => anyhow::bail!("SHENKO_BROKER_KV_CAPACITY_TOKENS must be valid UTF-8"),
        };
        let kv_block_size = match std::env::var("SHENKO_BROKER_KV_BLOCK_SIZE") {
            Ok(raw) => parse_broker_kv_block_size(Some(&raw))?,
            Err(std::env::VarError::NotPresent) => parse_broker_kv_block_size(None)?,
            Err(_) => anyhow::bail!("SHENKO_BROKER_KV_BLOCK_SIZE must be valid UTF-8"),
        };
        let domain = default_domain(admission);
        if let Some(tokens) = kv_capacity_tokens {
            domain.apply_kv_capacity(Some(tokens), crate::admission::CapacityProvenance::Configured);
        }
        let (mut broker, handle) = Self::with_runtime(
            match runtime { Some(runtime) => runtime, None => env_runtime()? },
            domain,
        )?;
        broker.explicit_kv_capacity_tokens = kv_capacity_tokens.is_some();
        broker.configured_kv_block_size = kv_block_size;
        if let Some(raw) = std::env::var_os("SHENKO_RECOVERY_DOMAINS") {
            let aliases: std::collections::BTreeMap<String, String> = serde_json::from_str(
                raw.to_str().ok_or_else(|| anyhow!("SHENKO_RECOVERY_DOMAINS must be UTF-8"))?,
            )?;
            for (origin, domain) in aliases { handle.domains.bind_recovery_origin(&origin, &domain)?; }
        }
        Ok((broker, handle))
    }

    /// Configure a compute-only concurrency budget. This does not assert a
    /// measured physical stream count or any KV residency capacity.
    pub fn with_capacity(max: u64) -> Result<(Self, BrokerHandle)> {
        Self::with_runtime(env_runtime()?, default_domain(AdmissionController::new(max)))
    }

    pub fn with_local_provider(provider: crate::local_provider::LocalModelProvider, max: u64) -> Result<(Self, BrokerHandle)> {
        provider.binding().validate_endpoint()?;
        let domain = default_domain(AdmissionController::new(max));
        Self::with_runtime(Arc::new(provider), domain)
    }

    /// Bind an explicitly configured real Anthropic provider without reading
    /// ambient credentials. Credentials stay separate from the validated
    /// endpoint; dispatch shares the ordinary broker queue and compute budget.
    pub fn with_anthropic_provider(
        provider: crate::provider::AnthropicProvider,
        max: u64,
    ) -> Result<(Self, BrokerHandle)> {
        provider.binding().validate_endpoint()?;
        let domain = default_domain(AdmissionController::new(max));
        Self::with_runtime(Arc::new(provider), domain)
    }

    /// Bind one installed provider runtime to one physical resource domain.
    ///
    /// This is the open path: the runtime may be any installed provider, and
    /// the domain is the deployment's explicit binding of that endpoint to the
    /// engine it really reaches.
    pub fn with_runtime(
        runtime: Arc<dyn ProviderRuntime>,
        domain: Arc<ResourceDomain>,
    ) -> Result<(Self, BrokerHandle)> {
        runtime.binding().validate_endpoint()?;
        let registry = Arc::new(ProviderRegistry::new());
        registry.install(Arc::clone(&runtime));
        Self::with_registry(registry, domain)
    }

    /// Bind the registry's primary runtime to the supplied physical domain.
    /// Additional runtime profiles use explicitly registered domains/aliases;
    /// they share this broker's queue, not an invented second budget.
    /// Invalid primary profile aliases fail construction before a queue is published.
    pub fn with_registry(
        registry: Arc<ProviderRegistry>,
        domain: Arc<ResourceDomain>,
    ) -> Result<(Self, BrokerHandle)> {
        Self::assemble(registry, domain)
    }

    fn assemble(
        registry: Arc<ProviderRegistry>,
        domain: Arc<ResourceDomain>,
    ) -> Result<(Self, BrokerHandle)> {
        let domains = Arc::new(ResourceDomainRegistry::new());
        domains.register(Arc::clone(&domain))?;
        let (tx, rx) = mpsc::unbounded_channel();
        // The binding comes from the installed runtime, not from a profile
        // table: the runtime is what actually executes the request.
        let binding = registry
            .primary_binding()
            .unwrap_or(ProviderBinding::Stub { codec: 2 });
        if let Some(runtime) = registry.runtime_for(&binding) {
            let domain_id = domain.identity().domain_id;
            for alias in [&runtime.profile().endpoint_origin, &runtime.profile().profile_id] {
                domains.bind_alias(alias, &domain_id)?;
            }
        }
        // The compute budget belongs to the physical domain; the handle and
        // the broker must observe the same counter.
        let admission = domain.admission().clone();
        let accounting = Arc::new(Mutex::new(HashMap::new()));
        let recovery_sources = Arc::new(Mutex::new(HashMap::new()));
        let accounting_changed = Arc::new(Notify::new());
        let kv = Arc::new(KvAllocator::new(
            Box::new(AutomaticKvPolicy::default()),
            KvCapabilities::default(),
        ));
        let domain_kv = Arc::new(Mutex::new(HashMap::from([
            (domain.identity().domain_id, Arc::clone(&kv)),
        ])));
        let error_sink = new_error_sink_cell();
        let health_observer: crate::health::HealthObserverCell = Arc::new(parking_lot::RwLock::new(None));
        let ended_inferences: crate::ended::EndedInferencesCell = Arc::new(parking_lot::RwLock::new(None));
        let stop = tokio_util::sync::CancellationToken::new();
        let (idle_samples, idle_observations) = mpsc::unbounded_channel::<IdleObservation>();
        Ok((
            Self {
                rx,
                idle_samples,
                idle_observations,
                domain: Arc::clone(&domain),
                domains: Arc::clone(&domains),
                registry: Arc::clone(&registry),
                accounting: Arc::clone(&accounting),
                recovery_sources: Arc::clone(&recovery_sources),
                accounting_changed: Arc::clone(&accounting_changed),
                kv: Arc::clone(&kv),
                error_sink: Arc::clone(&error_sink),
                health_observer: Arc::clone(&health_observer),
                ended_inferences: Arc::clone(&ended_inferences),
                explicit_kv_capacity_tokens: false,
                configured_kv_block_size: None,
                stop: stop.clone(),
            },
            BrokerHandle {
                tx,
                binding,
                admission,
                domain,
                domains,
                registry,
                accounting,
                recovery_sources,
                accounting_changed,
                kv,
                domain_kv,
                error_sink,
                health_observer,
                ended_inferences,
                handoff_closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                stop,
            },
        ))
    }

    /// Explicit offline construction; does not inspect ambient credentials and
    /// returns typed Unavailable rather than a fabricated successful completion.
    pub fn offline() -> Result<(Self, BrokerHandle)> {
        let registry = Arc::new(ProviderRegistry::new());
        registry.install(Arc::new(OfflineRuntime));
        let domain = default_domain(AdmissionController::nominal());
        Self::assemble(registry, domain)
    }

    /// Observe what the bound backend actually offers, and adopt what the
    /// residency pool may rely on.
    ///
    /// A probe whose result is only returned would leave the pool claiming
    /// nothing, so the discovered pool size and the demonstrated residency
    /// controls are applied to this domain here. An observation that reported
    /// no pool figure leaves the capacity unknown; nothing is estimated.
    pub async fn probe_capabilities(&self) -> Result<BackendCapabilitySnapshot> {
        let binding = self
            .registry
            .primary_binding()
            .ok_or_else(|| anyhow!("no provider runtime is installed"))?;
        let runtime = self.runtime_for(&binding)?;
        let snapshot = runtime.probe().await?;
        self.adopt_capabilities(&snapshot);
        Ok(snapshot)
    }

    /// Adopt one capability snapshot into the live residency pool.
    ///
    /// The pool takes the ContextKv figure the backend reported, with its own
    /// provenance, the controls the backend demonstrated and the identity the
    /// binding belongs to. Everything the snapshot left unknown stays unknown:
    /// no share, pause, spill, affinity or identity claim is invented from a
    /// backend that never showed it.
    ///
    /// The share is recomputed here, so a newly discovered pool or a newly
    /// demonstrated control reaches the existing leases instead of waiting for
    /// the next admission; a pool that shrank below its occupancy reclaims down
    /// to the new figure as part of that same step.
    pub fn adopt_capabilities(&self, snapshot: &BackendCapabilitySnapshot) -> KvCapabilities {
        let capabilities = KvCapabilities::from_snapshot(snapshot);
        self.domain.adopt_probed_capability_declaration(
            ProviderCapabilityDeclaration::from_snapshot(snapshot),
        );
        let mut adopted_kv = false;
        if let Some(entry) = snapshot.capacity(CapacityPool::ContextKv)
            && entry.value.is_some()
        {
            self.domain.apply_kv_capacity(entry.value, entry.provenance);
            adopted_kv = true;
        }
        let bound_model = self
            .registry
            .primary_binding()
            .map(|binding| binding.model().to_owned());
        if !adopted_kv
            && !self.explicit_kv_capacity_tokens
            && self.configured_kv_block_size.is_some()
            && let Some(observed) = crate::capability::discover_kv_capacity_with_block_size(
                &snapshot.backend_family,
                &snapshot.raw_evidence,
                self.configured_kv_block_size,
                bound_model.as_deref(),
            )
        {
            self.domain.apply_kv_capacity(Some(observed.tokens), observed.provenance);
        }
        let mut identity = ResidencyIdentity::from_snapshot(snapshot);
        identity.engine_identity = Some(self.domain.identity().engine_identity);
        let mut pool = self.domain.kv_mut();
        self.kv.adopt_identity(&mut pool, &identity);
        self.kv.apply_capabilities(&mut pool, capabilities);
        if let Err(error) = self.kv.rebalance(&mut pool) {
            warn!(%error, "observed KV capabilities adopted but residency rebalance failed");
        }
        capabilities
    }

    /// Read one bounded native metadata response before dispatch. The model
    /// must match exactly; no first-card fallback or capability name table.
    pub async fn discover_capabilities(&self) -> Result<ProviderCapabilities> {
        let binding = self
            .registry
            .primary_binding()
            .ok_or_else(|| anyhow!("no provider runtime is installed"))?;
        let runtime = self.runtime_for(&binding)?;
        let snapshot = runtime.probe().await?;
        // Startup discovery is also the moment the residency pool learns what
        // this backend offers; the metadata read below is only the model ceiling.
        self.adopt_capabilities(&snapshot);
        let binding = runtime.binding();
        capabilities_from_snapshot(&binding, &snapshot)
    }

    /// Count the tokens one request would send, when the binding supports it.
    pub async fn count_tokens(&self, request: &InferenceRequest) -> Result<TokenCount> {
        let runtime = self.runtime_for(&request.provider_binding)?;
        runtime.count_tokens(request).await
    }

    fn runtime_for(&self, binding: &ProviderBinding) -> Result<Arc<dyn ProviderRuntime>> {
        self.registry
            .runtime_for(binding)
            .ok_or_else(|| anyhow!("no installed provider runtime can serve this binding"))
    }

    fn finish(
        completed: CompletedRequest,
        accounting: &Accounting,
        recovery_sources: &RecoverySources,
        error_sink: &ErrorSinkCell,
        health_observer: &crate::health::HealthObserverCell,
    ) -> Result<()> {
        let CompletedRequest { request, receipt_sink, result, guard, resources, cause_report_attempted } = completed;
        let domain = &resources.domain;
        let kv = &resources.kv;
        let request_id = request.request_id;
        let settlement = (|| -> Result<()> {
            if let Some(sink) = receipt_sink {
                if let Err(error) = sink.record(&result) {
                    domain.quarantine(request_id, now_ms(), "model receipt not durably recorded");
                    match lock_broker_state(accounting, "accounting") {
                        Ok(mut accounting) => { accounting.insert(request_id,
                            AccountedRequest { resources: resources.clone(), charge: RequestCharge::Unknown(guard) }); }
                        Err(retention_error) => {
                            // Dropping an unreleased guard keeps occupancy even
                            // when its bookkeeping lock is unavailable.
                            return Err(error.context(format!(
                                "model receipt not durably recorded; retaining charge also failed: {retention_error:#}"
                            )));
                        }
                    }
                    return Err(error.context("model receipt not durably recorded; original charge retained"));
                }
            }
            // Dropping the receiver does not cancel the already executing
            // provider future or establish its remote termination.
            let mut accounting = lock_broker_state(accounting, "accounting")?;
            let mut sources = lock_broker_state(recovery_sources, "recovery_sources")?;
            let retired_source = match result.termination.kind {
                TerminationKind::ProviderTerminal | TerminationKind::TransportRejected | TerminationKind::NeverDispatched => {
                    accounting.remove(&request_id);
                    let source = sources.remove(&request_id);
                    domain.reconcile_debt(request_id);
                    kv.release_unknown_read(&mut domain.kv_mut(), &request_id.to_string());
                    if let Some(guard) = guard {
                        if result.termination.kind == TerminationKind::NeverDispatched {
                            guard.release_never_dispatched();
                        } else {
                            guard.release_terminal();
                        }
                    }
                    source
                }
                TerminationKind::Unknown => {
                    accounting.insert(request_id,
                        AccountedRequest { resources: resources.clone(), charge: RequestCharge::Unknown(guard) });
                    domain.quarantine(request_id, now_ms(), "the provider outcome could not be determined");
                    None
                }
            };
            drop(sources);
            drop(accounting);
            drop(retired_source);
            Ok(())
        })();
        if let Err(error) = settlement {
            domain.quarantine(request_id, now_ms(), "inference completion could not be durably settled");
            crate::error_sink::journal_runtime_error(error_sink, &report_for(
                &request, result.purpose, "BROKER_COMPLETION_FAILED",
                "inference completion could not be durably settled; original capacity retained",
            ));
            return Err(error.context(format!("inference completion settlement failed for {request_id}")));
        }
        // A cause report is fail-soft: it does not establish persistence or
        // release Unknown occupancy. The retained original receipt and guard
        // own recovery; only an outcome with no specific cause gets this report.
        if result.termination.kind == TerminationKind::Unknown && !cause_report_attempted {
            crate::error_sink::journal_runtime_error(
                error_sink,
                &report_for(&request, result.purpose, "INFERENCE_OUTCOME_UNKNOWN",
                    &format!("provider outcome unknown: {}", result.unknown_outcome_evidence())),
            );
        }
        crate::health::notify(health_observer, &request.provider_binding, &result);
        // The caller may have disappeared; the durable receipt above does not
        // depend on it.
        let _ = request.result_tx.send(result);
        Ok(())
    }

    /// 解析同一物理域内全部待探测的已安装 runtime（按规范化 endpoint origin 去重）。
    /// 先保留与原绑定精确匹配或同计算端点的 runtime，再合并归属到同一 `domain_id`
    /// 的其余独立端点：即使原绑定精确命中某个空闲副本，只要同域其他副本仍在运行，
    /// 仍会一并探测并 fail-closed。没有已安装 runtime 的独立恢复域返回空列表，
    /// 绝不拿其他物理域的 `/metrics` 释放该域欠账。
    fn probe_runtimes_for_debt(
        &self,
        original: &ProviderBinding,
        domain_id: &str,
    ) -> Vec<Arc<dyn ProviderRuntime>> {
        let same_domain = |runtime: &Arc<dyn ProviderRuntime>| {
            self.domains
                .resolve(runtime.profile())
                .is_ok_and(|resolved| resolved.identity().domain_id == domain_id)
        };
        let mut by_origin: std::collections::BTreeMap<String, Arc<dyn ProviderRuntime>> =
            std::collections::BTreeMap::new();
        if let Some(direct) = self
            .registry
            .runtime_for(original)
            .filter(same_domain)
            .or_else(|| {
                self.registry
                    .installed_bindings()
                    .into_iter()
                    .filter(|b| same_compute_endpoint(b, original))
                    .filter_map(|b| self.registry.runtime_for(&b))
                    .find(same_domain)
            })
        {
            let origin = normalize_legacy_endpoint(&direct.profile().endpoint_origin).to_owned();
            by_origin.insert(origin, direct);
        }
        for binding in self.registry.installed_bindings() {
            let Some(runtime) = self.registry.runtime_for(&binding) else { continue };
            if !same_domain(&runtime) {
                continue;
            }
            let origin = normalize_legacy_endpoint(&runtime.profile().endpoint_origin).to_owned();
            by_origin.entry(origin).or_insert(runtime);
        }
        by_origin.into_values().collect()
    }

    /// 观察前固定原请求和读取者。网络观测本身在调度循环之外执行：一个不可达
    /// 或缓慢的引擎不得拖慢其他域的提交、结算与停止处理；采样沿通道送回，按与
    /// 原来逐字相同的再校验结算。每个域的欠账都按自己的域探测：一个没人排队的
    /// 失败域也不该挡住其他域的准入与释放（docs/specs/inference.md 的隔离要求）。
    async fn observe_blocked_compute(
        &self,
        workers: &tokio_util::task::TaskTracker,
        in_flight: &Arc<Mutex<std::collections::HashSet<String>>>,
        unread: &Unread,
    ) {
        struct IdleProbeFlight {
            in_flight: Arc<Mutex<std::collections::HashSet<String>>>,
            key: String,
        }
        impl Drop for IdleProbeFlight {
            fn drop(&mut self) {
                if let Ok(mut active) = self.in_flight.lock() {
                    active.remove(&self.key);
                }
            }
        }
        let pending = {
            let Ok(accounting) = self.accounting.lock() else { return };
            let Ok(sources) = self.recovery_sources.lock() else { return };
            accounting
                .iter()
                .filter(|(_, e)| matches!(e.charge, RequestCharge::Unknown(_)))
                .filter_map(|(id, e)| {
                    sources
                        .get(id)
                        .map(|s| (*id, e.resources.domain.identity().domain_id, s.clone()))
                })
                .collect::<Vec<_>>()
        };
        if let Ok(mut unread) = unread.lock() {
            unread.retain(|id, _| pending.iter().any(|(debt, ..)| debt == id));
        }
        // One group per distinct endpoint set, so a shared engine behind many
        // debts is read once per model and check, never once per debt, and a
        // slow probe does not overlap with the next periodic check.
        let mut groups: LoadProbeGroups = HashMap::new();
        for (id, domain_id, source) in pending {
            let original = source.binding();
            let runtimes = self.probe_runtimes_for_debt(original, &domain_id);
            if runtimes.is_empty() {
                continue;
            }
            let endpoints = runtimes
                .iter()
                .map(|runtime| normalize_legacy_endpoint(&runtime.profile().endpoint_origin))
                .collect::<Vec<_>>()
                .join("\0");
            let model = original.model().to_owned();
            groups
                .entry(endpoints)
                .or_insert_with(|| (runtimes, HashMap::new()))
                .1
                .entry(model)
                .or_default()
                .push((id, source));
        }
        for (key, (runtimes, models)) in groups {
            let flight = {
                let Ok(mut active) = in_flight.lock() else { return };
                if !active.insert(key.clone()) {
                    continue;
                }
                IdleProbeFlight { in_flight: Arc::clone(in_flight), key }
            };
            let sample_tx = self.idle_samples.clone();
            let unread = Arc::clone(unread);
            let stop = self.stop.clone();
            let ledger = self.ended_inferences.read().clone();
            workers.spawn(async move {
                let _flight = flight;
                let probe = futures::future::join_all(models.into_iter().map(|(model, debts)| {
                    let (runtimes, unread) = (&runtimes, &unread);
                    async move {
                        let combined = async {
                            let mut total: Option<crate::capability::EngineLoad> = None;
                            for runtime in runtimes {
                                let load = runtime.engine_load(&model).await?;
                                total = Some(match total {
                                    None => load,
                                    Some(mut sum) => {
                                        sum.in_flight += load.in_flight;
                                        sum.engine_in_flight += load.engine_in_flight;
                                        sum.samples.extend(load.samples);
                                        sum
                                    }
                                });
                            }
                            total
                        };
                        let load = tokio::time::timeout(std::time::Duration::from_secs(3), combined).await.ok().flatten();
                        let Some(load) = load else { return outwaited(unread, debts) };
                        if let Ok(mut unread) = unread.lock() {
                            debts.iter().for_each(|(id, _)| { unread.remove(id); });
                        }
                        Some((load, debts))
                    }
                }));
                let Some(observed) = stop.run_until_cancelled(probe).await else { return };
                let ended = ended_debts(observed.into_iter().flatten().collect());
                if let Some(ledger) = ledger.filter(|_| !ended.is_empty()) {
                    let rows = ended.iter().map(|end| (end.request_id, end.samples.clone())).collect::<Vec<_>>();
                    let recorded = tokio::task::spawn_blocking(move || ledger.record(&rows)).await;
                    if let Err(error) = recorded.map_err(anyhow::Error::from).and_then(|recorded| recorded) {
                        warn!(error=%format!("{error:#}"), "已结束的旧请求没有写入 Store，重启后会再次占用计算");
                    }
                }
                for observation in ended {
                    let _ = sample_tx.send(observation);
                }
            });
        }
    }

    /// Settle one engine idle observation. The pinned reader must still be the
    /// original one and the charge must still be unknown: a completion that
    /// retired the reader meanwhile must not be reopened by a late sample.
    fn settle_idle_observation(&self, observation: IdleObservation) {
        let IdleObservation { request_id, source, samples } = observation;
        let Ok(mut accounting) = self.accounting.lock() else { return };
        let Ok(sources) = self.recovery_sources.lock() else { return };
        if !sources.get(&request_id).is_some_and(|current| Arc::ptr_eq(current, &source)) { return; }
        let Some(entry) = accounting.get_mut(&request_id) else { return };
        if let RequestCharge::Unknown(guard) = &mut entry.charge {
            if let Some(guard) = guard.take() { guard.release_idle_compute(); }
            entry.resources.domain.reconcile_debt(request_id);
            entry.charge = RequestCharge::EngineIdle(samples.clone());
            info!(request_id=%request_id, samples=?samples, "原推理结果仍未知，已从引擎观测释放计算占用");
        }
    }

    pub async fn run(mut self) {
        info!("inference broker running");
        let (completed_tx, mut completed_rx) = mpsc::unbounded_channel::<CompletedRequest>();
        let mut queue = FairQueue::default();
        let mut input_closed = false;
        let mut inflight = 0_u64;
        let mut prefer_input = false;
        let workers = tokio_util::task::TaskTracker::new();
        let in_flight_idle_probes = Arc::new(Mutex::new(std::collections::HashSet::new()));
        let unread = Unread::default();
        let mut stopping = false;
        let mut next_compute_check = tokio::time::Instant::now();
        enum Event {
            Completed(Option<CompletedRequest>),
            Incoming(Option<Submission>),
            IdleObservation(Option<IdleObservation>),
            AccountingChanged,
            CheckUnknownCompute,
            Stop,
        }

        loop {
            if self.stop.is_cancelled() && !stopping {
                stopping = true;
                self.rx.close();
            }
            // Move the submissions already waiting at this dispatch boundary
            // into the priority lanes before spending a newly free slot.
            // Otherwise a background queue can dispatch ahead of a fresh IM
            // merely because the completion arm won the previous select.
            // Snapshot the count: a producer flood cannot starve settlement.
            let ready = self.rx.len();
            for _ in 0..ready {
                match self.rx.try_recv() {
                    Ok(submission) => queue.push(submission),
                    Err(mpsc::error::TryRecvError::Disconnected) => {
                        input_closed = true;
                        break;
                    }
                    Err(mpsc::error::TryRecvError::Empty) => break,
                }
            }
            // Visit each ready submission at most once. A blocked physical
            // domain must not prevent another domain from running; put its
            // requests back in their original lane order after this pass.
            let ready = queue.len();
            let mut blocked = Vec::new();
            for _ in 0..ready {
                let rotation = (queue.main_next, queue.normal_child_next, queue.last_was_urgent);
                let submission = queue.pop().expect(
                    "invariant: FairQueue::is_empty and pop inspect the same lanes without intervening mutation"
                );
                if stopping {
                    // This submission never acquired a physical slot or
                    // crossed this broker's send boundary. Publish its exact
                    // queued cancellation without inventing a compute charge.
                    let result = crate::execution::stopped_before_dispatch(&submission.request, submission.purpose);
                    let completed = CompletedRequest {
                        request: submission.request, receipt_sink: submission.receipt_sink,
                        result, guard: None, resources: submission.resources,
                        cause_report_attempted: false,
                    };
                    if let Err(error) = Self::finish(completed, &self.accounting,
                        &self.recovery_sources, &self.error_sink, &self.health_observer)
                    {
                        warn!(error=%format!("{error:#}"), "queued inference stop could not be durably settled");
                    }
                    continue;
                }
                let Some(guard) = submission.resources.domain.try_admit() else {
                    // A failed admission does not consume a fairness turn.
                    (queue.main_next, queue.normal_child_next, queue.last_was_urgent) = rotation;
                    blocked.push(submission);
                    continue;
                };
                let registry = Arc::clone(&self.registry);
                let error_sink = Arc::clone(&self.error_sink);
                let health_observer = Arc::clone(&self.health_observer);
                let accounting = Arc::clone(&self.accounting);
                let recovery_sources = Arc::clone(&self.recovery_sources);
                let completed_tx = completed_tx.clone();
                let stop = self.stop.clone();
                workers.spawn(async move {
                    let Submission { request, receipt_sink, purpose, stream, resources } = submission;
                    let executed = execute_request(
                        &request,
                        receipt_sink.as_ref(),
                        purpose,
                        stream,
                        &ExecutionContext {
                            registry: &registry,
                            domain: &resources.domain,
                            kv: &resources.kv,
                            error_sink: &error_sink,
                            stop: &stop,
                        },
                    )
                    .await;
                    let completed = CompletedRequest {
                        request,
                        receipt_sink,
                        result: executed.result,
                        cause_report_attempted: executed.cause_report_attempted,
                        guard: Some(guard),
                        resources,
                    };
                    if let Err(failed) = completed_tx.send(completed) {
                        // Losing the dispatch loop does not revoke the
                        // original durable receipt owner's completion.
                        let completed = failed.0;
                        if let Err(error) = Self::finish(completed, &accounting, &recovery_sources, &error_sink, &health_observer) {
                            warn!(error=%format!("{error:#}"), "model completion settlement failed");
                        }
                    }
                });
                inflight += 1;
            }
            for submission in blocked.into_iter().rev() {
                queue.lanes[submission.request.priority as usize].push_front(submission);
            }

            if input_closed && queue.is_empty() && inflight == 0 {
                break;
            }

            // One event per round, alternating priority when both channels stay
            // ready. Neither a completion flood nor an inbound flood can prevent
            // the other side from being reaped on the next round.
            // Unknown debt is repaid only by real evidence; the idle-evidence
            // probe must not depend on queued work, because the retained
            // charge itself blocks the domain's next admission.
            let needs_compute_check = !stopping && self.accounting.lock().is_ok_and(|accounting|
                accounting.values().any(|entry| matches!(entry.charge, RequestCharge::Unknown(_))));
            let event = if prefer_input {
                tokio::select! {
                    biased;
                    _ = self.stop.cancelled(), if !stopping => Event::Stop,
                    incoming = self.rx.recv(), if !input_closed => Event::Incoming(incoming),
                    completed = completed_rx.recv(), if inflight > 0 => Event::Completed(completed),
                    _observation = self.idle_observations.recv() => Event::IdleObservation(_observation),
                    _ = self.accounting_changed.notified() => Event::AccountingChanged,
                    _ = queue.capacity_changed() => Event::AccountingChanged,
                    _ = tokio::time::sleep_until(next_compute_check), if needs_compute_check => Event::CheckUnknownCompute,
                    else => std::future::pending::<Event>().await,
                }
            } else {
                tokio::select! {
                    biased;
                    _ = self.stop.cancelled(), if !stopping => Event::Stop,
                    completed = completed_rx.recv(), if inflight > 0 => Event::Completed(completed),
                    incoming = self.rx.recv(), if !input_closed => Event::Incoming(incoming),
                    _observation = self.idle_observations.recv() => Event::IdleObservation(_observation),
                    _ = self.accounting_changed.notified() => Event::AccountingChanged,
                    _ = queue.capacity_changed() => Event::AccountingChanged,
                    _ = tokio::time::sleep_until(next_compute_check), if needs_compute_check => Event::CheckUnknownCompute,
                    else => std::future::pending::<Event>().await,
                }
            };
            match event {
                Event::Completed(completed) => {
                    if let Some(completed) = completed {
                        inflight -= 1;
                        if let Err(error) = Self::finish(completed, &self.accounting, &self.recovery_sources, &self.error_sink, &self.health_observer) {
                            warn!(error=%format!("{error:#}"), "model completion settlement failed");
                        }
                    }
                    prefer_input = true;
                }
                Event::Incoming(incoming) => {
                    match incoming {
                        Some(req) => queue.push(req),
                        None => input_closed = true,
                    }
                    prefer_input = false;
                }
                Event::IdleObservation(observation) => {
                    if let Some(observation) = observation {
                        self.settle_idle_observation(observation);
                    }
                }
                Event::CheckUnknownCompute => {
                    self.observe_blocked_compute(&workers, &in_flight_idle_probes, &unread).await;
                    next_compute_check = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
                }
                Event::AccountingChanged => {}
                Event::Stop => {}
            }
        }
        // Completion delivery and the worker future returning are different
        // boundaries. Join every owned local worker before the runner ends.
        workers.close();
        workers.wait().await;
        info!("inference broker stopped");
    }
}

pub(crate) fn capabilities_from_snapshot(
    binding: &ProviderBinding, snapshot: &BackendCapabilitySnapshot,
) -> Result<ProviderCapabilities> {
    let mut has_more = false;
    let mut capabilities = None;
    for document in &snapshot.raw_evidence {
        // Metrics and diagnostics are separate evidence, not failed model
        // lists. A document presenting a data member must parse as one.
        if document.get("data").is_none() {
            continue;
        }
        let list = ModelMetadataList::deserialize(document)
            .map_err(|error| InvalidModelMetadata(error.to_string()))?;
        has_more |= list.has_more == Some(true);
        for metadata in list.data {
            if metadata.id != binding.model() {
                continue;
            }
            let observed = ProviderCapabilities::from_metadata(binding.clone(), metadata)
                .map_err(|error| InvalidModelMetadata(error.to_string()))?;
            if capabilities.as_ref().is_some_and(|prior| prior != &observed) {
                return Err(InvalidModelMetadata("conflicting observations for the bound model".into()).into());
            }
            capabilities = Some(observed);
        }
    }
    if let Some(mut capabilities) = capabilities {
        apply_local_limits(&mut capabilities, |key| std::env::var(key).ok())
            .map_err(|error| InvalidModelMetadata(error.to_string()))?;
        return Ok(capabilities);
    }
    Err(ProtocolError::new(
        if has_more { "PROVIDER_MODEL_METADATA_INCOMPLETE" } else { "PROVIDER_MODEL_METADATA_MISSING" },
        ErrorScope::Request,
        RetryStrategy::NewRevision,
    ).with_details(serde_json::json!({ "model": binding.model(), "has_more": has_more })).into())
}

fn apply_local_limits(caps: &mut ProviderCapabilities, get: impl Fn(&str) -> Option<String>) -> Result<()> {
    let endpoint = match &caps.binding {
        ProviderBinding::Local { base_url, .. } => base_url,
        ProviderBinding::Profile { profile, .. }
            if matches!(profile.backend_family, crate::profile::BackendFamily::Vllm | crate::profile::BackendFamily::OpenAiCompatible)
                && matches!(profile.api_protocol(), crate::ApiProtocol::OpenAiCompletions | crate::ApiProtocol::OpenAiResponses) => &profile.endpoint_origin,
        _ => return Ok(()),
    };
    // An unset SHENKO_LOCAL_MODEL means the default local model: from_env
    // falls back to DEFAULT_MODEL, and with_compat seals that same identity
    // into a profile envelope, so both binding kinds fall back identically.
    let configured_model = get("SHENKO_LOCAL_MODEL");
    let model = configured_model.as_deref().or(Some(crate::local_provider::DEFAULT_MODEL));
    let configured_url = get("SHENKO_LOCAL_MODEL_URL");
    let url = configured_url.as_deref()
        .map(str::trim)
        .filter(|url| !url.trim_end_matches('/').is_empty());
    // A local binding IS the local runtime: without the URL variable it
    // stands as the local declaration, so its limits still apply. With the
    // variable present — for either binding kind — the configured endpoint
    // and model must match exactly before local limits carry over, so a
    // remote profile never inherits local configuration.
    let scoped = match (&caps.binding, url) {
        (ProviderBinding::Local { .. }, None) => true,
        (_, Some(url)) => url.trim_end_matches('/') == endpoint.trim_end_matches('/')
            && model == Some(caps.binding.model()),
        (_, None) => false,
    };
    if !scoped {
        return Ok(());
    }
    caps.max_context_tokens = clamp_local_max_context_from(
        caps.max_context_tokens, get("SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS").as_deref(),
    )?;
    // A profile's image permissions and count limits come from its own
    // metadata. A local text ceiling grants no permission to send originals.
    if matches!(caps.binding, ProviderBinding::Local { .. }) {
        let max_images = get("SHENKO_LOCAL_MODEL_MAX_IMAGES_PER_REQUEST");
        if let Some(vision) = caps.vision.as_mut() {
            if vision.max_images_per_request.is_none() {
                vision.max_images_per_request = parse_local_max_images_per_request(max_images.as_deref())?;
            }
        } else {
            caps.vision = parse_local_vision_caps_from(
                get("SHENKO_LOCAL_MODEL_VISION_PATCH_PX").as_deref(),
                get("SHENKO_LOCAL_MODEL_VISION_MAX_IMAGE_CONTEXT").as_deref(),
                max_images.as_deref(), caps.max_context_tokens,
            )?;
        }
        if let Some(vision) = caps.vision.as_mut() && vision.video_clip_frames.is_none() {
            vision.video_clip_frames = parse_local_video_clip_frames(get("SHENKO_LOCAL_MODEL_VIDEO_CLIP_FRAMES").as_deref())?;
        }
    }
    Ok(())
}

/// Declares that the local engine takes `video` parts, and the most frames one
/// part may hold. Without it frames are sent as single images.
fn parse_local_video_clip_frames(raw: Option<&str>) -> Result<Option<u32>> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else { return Ok(None) };
    let frames: u32 = raw.parse().map_err(|_| anyhow!("SHENKO_LOCAL_MODEL_VIDEO_CLIP_FRAMES must be a non-negative integer"))?;
    Ok((frames > 0).then_some(frames))
}

/// Conservative default per-request image ceiling for local OpenAI-compatible
/// multimodal engines (e.g. vLLM) when vision is active and
/// `SHENKO_LOCAL_MODEL_MAX_IMAGES_PER_REQUEST` is unset. Set to `0` for unlimited.
const DEFAULT_LOCAL_MAX_IMAGES_PER_REQUEST: u32 = 5;

fn parse_local_max_images_per_request(raw: Option<&str>) -> Result<Option<u32>> {
    let raw = raw.map(str::trim).filter(|value| !value.is_empty());
    match raw {
        None => Ok(Some(DEFAULT_LOCAL_MAX_IMAGES_PER_REQUEST)),
        Some(value) => {
            let parsed: u32 = value.parse().map_err(|_| {
                anyhow!("SHENKO_LOCAL_MODEL_MAX_IMAGES_PER_REQUEST must be a non-negative integer")
            })?;
            Ok((parsed > 0).then_some(parsed))
        }
    }
}

/// Optional effective local context ceiling (`SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS`).
/// A known serving limit is only narrowed by the ceiling (the smaller value
/// wins); when the served limit is unknown, the configured ceiling itself is
/// the explicit effective limit.
fn clamp_local_max_context_from(
    observed: Option<u32>,
    cap_raw: Option<&str>,
) -> Result<Option<u32>> {
    let Some(raw) = cap_raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(observed);
    };
    let cap: u32 = raw
        .parse()
        .map_err(|_| anyhow!("SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS must be a positive integer"))?;
    ensure!(cap > 0, "SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS must be >= 1");
    Ok(Some(observed.map_or(cap, |limit| limit.min(cap))))
}

/// Optional explicit operator-declared vision envelope for local OpenAI-compatible
/// endpoints (e.g. vLLM) whose `/v1/models` omits `patch_px` / `max_image_context`.
/// Never inferred from a model name: when unset, vision remains `None` (Decision 0008).
fn parse_local_vision_caps_from(
    patch_px_raw: Option<&str>,
    max_image_context_raw: Option<&str>,
    max_images_per_request_raw: Option<&str>,
    max_context_tokens: Option<u32>,
) -> Result<Option<ProviderVisionCaps>> {
    let patch_px_raw = patch_px_raw.map(str::trim).filter(|value| !value.is_empty());
    let max_image_context_raw = max_image_context_raw
        .map(str::trim)
        .filter(|value| !value.is_empty());
    if patch_px_raw.is_none() && max_image_context_raw.is_none() {
        return Ok(None);
    }
    let patch_px: u32 = patch_px_raw
        .ok_or_else(|| anyhow!("SHENKO_LOCAL_MODEL_VISION_PATCH_PX is required when declaring local vision"))?
        .parse()
        .map_err(|_| anyhow!("SHENKO_LOCAL_MODEL_VISION_PATCH_PX must be a positive integer"))?;
    ensure!(patch_px > 0, "SHENKO_LOCAL_MODEL_VISION_PATCH_PX must be >= 1");
    let max_image_context = match max_image_context_raw {
        Some(raw) => {
            let parsed: u32 = raw
                .parse()
                .map_err(|_| anyhow!("SHENKO_LOCAL_MODEL_VISION_MAX_IMAGE_CONTEXT must be a positive integer"))?;
            ensure!(parsed > 0, "SHENKO_LOCAL_MODEL_VISION_MAX_IMAGE_CONTEXT must be >= 1");
            parsed
        }
        None => max_context_tokens.ok_or_else(|| {
            anyhow!("SHENKO_LOCAL_MODEL_VISION_MAX_IMAGE_CONTEXT is required when model metadata omits max_context_tokens")
        })?,
    };
    let max_images_per_request = parse_local_max_images_per_request(max_images_per_request_raw)?;
    Ok(Some(ProviderVisionCaps {
        max_image_context,
        patch_px,
        max_images_per_request,
        video_clip_frames: None,
    }))
}

/// The provider runtime selected from the environment.
fn env_runtime() -> Result<Arc<dyn ProviderRuntime>> {
    if std::env::var("SHENKO_PI_AI_BRIDGE_SCRIPT")
        .ok()
        .is_some_and(|path| !path.trim().is_empty())
    {
        let provider = crate::pi_ai_bridge::PiAiBridgeProvider::from_env()?;
        info!(
            model = %provider.profile().model_id,
            endpoint = %provider.profile().endpoint_origin,
            "pi-ai data-plane bridge provider selected with native Rust KV telemetry probe"
        );
        return Ok(Arc::new(provider));
    }
    if std::env::var("SHENKO_USE_LOCAL_MODEL").as_deref() == Ok("1") {
        let provider = crate::local_provider::LocalModelProvider::from_env()?;
        info!(model=%provider.model, "local model provider selected (docs/specs/nodes.md#spec-22-1)");
        return Ok(Arc::new(provider));
    }
    if let Some(provider) = crate::provider::AnthropicProvider::from_env() {
        info!("Anthropic API key found — real inference enabled");
        return Ok(Arc::new(provider));
    }
    info!("no inference provider configured — typed unavailable mode");
    Ok(Arc::new(OfflineRuntime))
}

fn parse_positive_broker_u64(name: &str, raw: Option<&str>) -> Result<Option<u64>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    let value: u64 = trimmed
        .parse()
        .map_err(|_| anyhow!("{name} must be a positive integer, got {raw:?}"))?;
    ensure!(value >= 1, "{name} must be >= 1");
    Ok(Some(value))
}

/// Parse an optional `SHENKO_BROKER_MAX_CONCURRENT` value into the broker's
/// software compute admission budget. Unset keeps the nominal estimated budget;
/// zero or malformed values fail construction loudly.
fn parse_broker_max_concurrent(raw: Option<&str>) -> Result<AdmissionController> {
    match parse_positive_broker_u64("SHENKO_BROKER_MAX_CONCURRENT", raw)? {
        Some(max) => Ok(AdmissionController::new(max)),
        None => Ok(AdmissionController::nominal()),
    }
}

/// Parse an optional `SHENKO_BROKER_KV_CAPACITY_TOKENS` value into an explicit
/// `Configured` KV residency pool size in tokens. Unset leaves the pool
/// unknown until observed; zero or malformed values fail construction loudly.
fn parse_broker_kv_capacity_tokens(raw: Option<&str>) -> Result<Option<u64>> {
    parse_positive_broker_u64("SHENKO_BROKER_KV_CAPACITY_TOKENS", raw)
}

/// Parse an optional `SHENKO_BROKER_KV_BLOCK_SIZE` value (tokens per KV block).
/// Unset disables block-size derivation; zero or malformed values fail loudly.
fn parse_broker_kv_block_size(raw: Option<&str>) -> Result<Option<u64>> {
    parse_positive_broker_u64("SHENKO_BROKER_KV_BLOCK_SIZE", raw)
}

/// The default physical domain of an unclassified deployment.
///
/// The engine identity is unknown, so the domain offers no hard guarantee; it
/// only keeps one conservative budget for everything this deployment runs. A
/// deployment that knows its engines binds them explicitly.
fn default_domain(admission: AdmissionController) -> Arc<ResourceDomain> {
    let capacity = admission.capacity();
    ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: "default.unclassified".into(),
            engine_identity: "unclassified".into(),
            engine_incarnation: None,
            epoch: 1,
        },
        capacity.value.unwrap_or(1),
        capacity.provenance,
        None,
        crate::admission::CapacityProvenance::Unknown,
    )
}

#[cfg(test)]
fn scheduling_domain(admission: AdmissionController) -> Arc<ResourceDomain> {
    let capacity = admission.capacity();
    ResourceDomain::new(
        ResourceDomainIdentity {
            domain_id: "scheduling.fixture".into(),
            engine_identity: "scheduling-fixture".into(),
            engine_incarnation: None,
            epoch: 1,
        },
        capacity.value.unwrap_or(1),
        capacity.provenance,
        Some(65_536),
        crate::admission::CapacityProvenance::Configured,
    )
}

/// The typed unavailable runtime.
struct OfflineRuntime;

#[async_trait::async_trait]
impl ProviderRuntime for OfflineRuntime {
    fn profile(&self) -> &crate::profile::ProviderProfile {
        static PROFILE: std::sync::LazyLock<crate::profile::ProviderProfile> = std::sync::LazyLock::new(|| crate::profile::ProviderProfile {
            profile_id: "provider.unavailable".into(),
            revision: 2,
            backend_family: crate::profile::BackendFamily::Other("unavailable".into()),
            transport: crate::profile::TransportKind::HttpJson,
            endpoint_origin: "http://127.0.0.1:0".into(),
            model_id: "stub".into(),
            api_version: None,
            sdk: None,
            request_schema_revision: 2,
            response_schema_revision: 2,
            gateway_profile: None,
            beta_features: Vec::new(),
            sampling: crate::profile::SamplingCapabilities::default(),
            auth: crate::profile::AuthBinding::none(),
            usage: crate::profile::UsageFieldMapping::default(),
            native_namespaces: Vec::new(),
            resource_domain_id: "default.unclassified".into(),
            engine_incarnation: None,
            default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
            serializer_revision: 2,
            local_request_timeout_ms: None,
            process_generation: None,
            api_protocol: None,
            compat: None,
        });
        &PROFILE
    }

    fn binding(&self) -> ProviderBinding {
        ProviderBinding::Stub { codec: 2 }
    }

    fn available(&self) -> bool {
        false
    }

    fn declaration(&self) -> ProviderCapabilityDeclaration {
        // This runtime never attempts a model call, so it declares the refusal
        // instead of leaving the caller to discover it after enqueueing.
        ProviderCapabilityDeclaration::refused()
    }

    async fn complete(&self, _request: &InferenceRequest) -> Result<InferenceResponse> {
        Err(anyhow!("no provider is configured"))
    }

    async fn stream(
        &self,
        _request: &InferenceRequest,
        _publisher: &BoundedStreamPublisher,
    ) -> Result<crate::stream::StreamOutcome> {
        Err(anyhow!("no provider is configured"))
    }

    async fn count_tokens(&self, _request: &InferenceRequest) -> Result<TokenCount> {
        Err(anyhow!("no provider is configured"))
    }

    async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
        Err(anyhow!("no provider is configured"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admission::{CapacityPool, CapacityProvenance};
    use crate::request::{
        InferenceMessage, InferencePayload, InferencePriority, InferenceStatus,
        TerminationEvidence, TokenUsage, WireErrorCode,
    };
    use crate::stream::{
        SseDecoder, SseFrame, StreamBatch, StreamEvent, StreamSinkError,
        parse_anthropic_frame, parse_openai_frame,
    };
    use shenko_types::ids::{ControllerEpoch, EntityId};
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::time::Duration;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::sync::{Semaphore, mpsc, oneshot};

    #[derive(Default)]
    struct RecordingHealth(Mutex<Vec<(EntityId, ProviderBinding, crate::health::BindingUsability)>>);
    impl crate::health::InferenceHealthObserver for RecordingHealth {
        fn observe(&self, binding: &ProviderBinding, result: &InferenceResult) -> Result<()> {
            self.0.lock().unwrap().push((result.request_id, binding.clone(), crate::health::inference_usability(result)));
            Ok(())
        }
    }

    struct ControlledProvider {
        binding: ProviderBinding,
        starts: mpsc::UnboundedSender<(EntityId, InferencePriority)>,
        gate: Arc<Semaphore>,
        active: AtomicU64,
        max_active: AtomicU64,
        panic_next: AtomicBool,
    }

    struct ActiveCall<'a>(&'a AtomicU64);
    impl Drop for ActiveCall<'_> {
        fn drop(&mut self) { self.0.fetch_sub(1, Ordering::SeqCst); }
    }

    impl ControlledProvider {
        fn new() -> (
            Arc<Self>,
            mpsc::UnboundedReceiver<(EntityId, InferencePriority)>,
        ) {
            let (starts, starts_rx) = mpsc::unbounded_channel();
            (
                Arc::new(Self {
                    binding: ProviderBinding::Local {
                        base_url: "http://127.0.0.1".into(),
                        model: "controlled-fixture".into(),
                        allow_invalid_certs: false,
                        serializer_revision: crate::local_provider::SERIALIZER_REVISION,
                        default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
                        request_timeout_ms: None,
                    },
                    starts,
                    gate: Arc::new(Semaphore::new(0)),
                    active: AtomicU64::new(0),
                    max_active: AtomicU64::new(0),
                    panic_next: AtomicBool::new(false),
                }),
                starts_rx,
            )
        }

        async fn next_start(
            rx: &mut mpsc::UnboundedReceiver<(EntityId, InferencePriority)>,
        ) -> (EntityId, InferencePriority) {
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("timed out waiting for fixture dispatch")
                .expect("fixture start channel remains open")
        }
    }

    #[async_trait::async_trait]
    impl ProviderRuntime for ControlledProvider {
        fn profile(&self) -> &crate::profile::ProviderProfile {
            static PROFILE: std::sync::LazyLock<crate::profile::ProviderProfile> = std::sync::LazyLock::new(|| crate::profile::ProviderProfile {
                profile_id: "local.openai.chat_completions".into(),
                revision: crate::local_provider::SERIALIZER_REVISION,
                backend_family: crate::profile::BackendFamily::OpenAiCompatible,
                transport: crate::profile::TransportKind::HttpJson,
                endpoint_origin: "http://127.0.0.1".into(),
                model_id: "controlled-fixture".into(),
                api_version: None,
                sdk: None,
                request_schema_revision: crate::local_provider::SERIALIZER_REVISION,
                response_schema_revision: crate::local_provider::SERIALIZER_REVISION,
                gateway_profile: None,
                beta_features: Vec::new(),
                sampling: crate::profile::SamplingCapabilities::default(),
                auth: crate::profile::AuthBinding::none(),
                usage: crate::profile::UsageFieldMapping {
                    input_tokens_path: Some("usage.prompt_tokens".into()),
                    output_tokens_path: Some("usage.completion_tokens".into()),
                    cache_read_tokens_path: None,
                    cache_write_tokens_path: None,
                },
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

        async fn complete(&self, req: &InferenceRequest) -> Result<InferenceResponse> {
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            let _active = ActiveCall(&self.active);
            self.max_active.fetch_max(active, Ordering::SeqCst);
            self.starts.send((req.request_id, req.priority)).unwrap();
            let _permit = self
                .gate
                .clone()
                .acquire_owned()
                .await
                .expect("fixture gate remains open");
            // Each request needs an explicit test release. Returning the
            // semaphore permit here would let completed work release its
            // successor and make this gate useless.
            std::mem::forget(_permit);
            assert!(!self.panic_next.swap(false, Ordering::SeqCst),
                "controlled provider panic after original dispatch");
            Ok(InferenceResponse {
                content: "controlled fixture".into(),
                reasoning: None,
                stop_reason: "end_turn".into(),
                raw_response: r#"{"fixture":true,"stop_reason":"end_turn"}"#.into(),
                usage: Some(TokenUsage {
                    input_tokens: Some(1),
                    output_tokens: Some(1),
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                }),
                ratelimit_headers: Vec::new(),
                citations: Vec::new(),
                tool_calls: Vec::new(),
            })
        }

        async fn stream(
            &self,
            request: &InferenceRequest,
            publisher: &BoundedStreamPublisher,
        ) -> Result<crate::stream::StreamOutcome> {
            // The fixture really streams: the public text is published in two
            // deltas, the second one carrying a control line that must never
            // reach the reader surface.
            self.starts.send((request.request_id, request.priority)).unwrap();
            publisher.push(
                crate::stream::StreamEvent::TextDelta { text: "第一段。".into() },
                1,
            )?;
            publisher.push(
                crate::stream::StreamEvent::TextDelta {
                    text: "第二段。\n[reply:private:12345] 不该出现在公开流里\n".into(),
                },
                2,
            )?;
            publisher.push(
                crate::stream::StreamEvent::MessageStop { stop_reason: "end_turn".into() },
                3,
            )?;
            Ok(crate::stream::StreamOutcome {
                response: InferenceResponse {
                    content: "第一段。\n第二段。\n[reply:private:12345] 不该出现在公开流里\n".into(),
                    reasoning: None,
                    stop_reason: "end_turn".into(),
                    raw_response: r#"{"fixture":true,"stop_reason":"end_turn"}"#.into(),
                    usage: Some(TokenUsage {
                        input_tokens: Some(1),
                        output_tokens: Some(4),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                    }),
                    ratelimit_headers: Vec::new(),
                    citations: Vec::new(),
                    tool_calls: Vec::new(),
                },
                events: 3,
                batches: 1,
            })
        }

        async fn count_tokens(&self, _request: &InferenceRequest) -> Result<TokenCount> {
            Err(anyhow!("the fixture does not count tokens"))
        }

        async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
            Err(anyhow!("the fixture does not probe"))
        }
    }

    /// A durable journal that records exactly what the publisher wrote.
    struct RecordingJournal {
        opened: Mutex<Vec<ProviderBinding>>,
        batches: Mutex<Vec<StreamBatch>>,
        terminals: Mutex<Vec<TerminationEvidence>>,
        closed: AtomicU64,
    }

    impl RecordingJournal {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                opened: Mutex::new(Vec::new()),
                batches: Mutex::new(Vec::new()),
                terminals: Mutex::new(Vec::new()),
                closed: AtomicU64::new(0),
            })
        }

        /// Every journaled event across all batches, in wire order.
        fn journaled_events(&self) -> Vec<StreamEvent> {
            self.batches
                .lock()
                .expect("journal batches poisoned")
                .iter()
                .flat_map(|batch| batch.events.clone())
                .collect()
        }
    }

    impl StreamJournalSink for RecordingJournal {
        fn open_stream(
            &self,
            _request_id: EntityId,
            binding: &ProviderBinding,
        ) -> Result<(), StreamSinkError> {
            self.opened
                .lock()
                .expect("journal opens poisoned")
                .push(binding.clone());
            Ok(())
        }

        fn append_batch(
            &self,
            _request_id: EntityId,
            batch: &StreamBatch,
        ) -> Result<(), StreamSinkError> {
            self.batches
                .lock()
                .expect("journal batches poisoned")
                .push(batch.clone());
            Ok(())
        }

        fn append_terminal(
            &self,
            _request_id: EntityId,
            terminal: &TerminationEvidence,
        ) -> Result<(), StreamSinkError> {
            self.terminals
                .lock()
                .expect("journal terminals poisoned")
                .push(terminal.clone());
            Ok(())
        }

        fn close_stream(&self, _request_id: EntityId) -> Result<(), StreamSinkError> {
            self.closed.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn fair_rotation_real_concurrency_fifo_and_zero_capacity_queueing() {
        let submit = |handle: &BrokerHandle, priority| {
            let request_id = EntityId::new();
            let (result_tx, result_rx) = oneshot::channel();
            handle
                .submit(InferenceRequest {
                    request_id,
                    agent_id: EntityId::new(),
                    conversation_id: EntityId::new(),
                    provider_binding: handle.binding().clone(),
                    priority,
                    epoch: ControllerEpoch(1),
                    payload: InferencePayload {
                        system_prompt: String::new(),
                        messages: vec![InferenceMessage::text(
                            "user",
                            "controlled scheduling fixture",
                        )],
                        max_tokens: Some(16),
                        tools: vec![],
                        native_options: BTreeMap::new(),
                    },
                    result_tx,
                })
                .unwrap();
            (request_id, result_rx)
        };

        // C=1: continuous Subject work cannot starve Low children.
        let (provider, mut starts) = ControlledProvider::new();
        let (broker, handle) = Broker::with_runtime(provider.clone(), scheduling_domain(AdmissionController::new(1))).unwrap();
        let (subject_one, subject_one_rx) = submit(&handle, InferencePriority::Subject);
        let (low_one, low_one_rx) = submit(&handle, InferencePriority::Low);
        let (subject_two, subject_two_rx) = submit(&handle, InferencePriority::Subject);
        let (low_two, low_two_rx) = submit(&handle, InferencePriority::Low);
        let run = tokio::spawn(broker.run());
        for (index, expected) in [subject_one, low_one, subject_two, low_two]
            .into_iter()
            .enumerate()
        {
            let observed = ControlledProvider::next_start(&mut starts).await;
            assert_eq!(observed.0, expected, "dispatch index {index}");
            assert_eq!(
                handle.active_count(),
                1,
                "active after dispatch index {index}"
            );
            provider.gate.add_permits(1);
        }
        for rx in [subject_one_rx, low_one_rx, subject_two_rx, low_two_rx] {
            assert_eq!(rx.await.unwrap().status, InferenceStatus::Success);
        }
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
        let observer = handle.admission.clone();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observer.active_count(), 0);

        // A fresh IM queued while one background generation runs wins its
        // next finite boundary, even when ordinary submissions arrived first.
        let (provider, mut starts) = ControlledProvider::new();
        let (broker, handle) = Broker::with_runtime(provider.clone(), scheduling_domain(AdmissionController::new(1))).unwrap();
        let (running, running_rx) = submit(&handle, InferencePriority::Low);
        let run = tokio::spawn(broker.run());
        assert_eq!(ControlledProvider::next_start(&mut starts).await.0, running);
        let (background, background_rx) = submit(&handle, InferencePriority::Low);
        tokio::task::yield_now().await;
        let (interactive, interactive_rx) = submit(&handle, InferencePriority::Urgent);
        provider.gate.add_permits(1);
        assert_eq!(ControlledProvider::next_start(&mut starts).await.0, interactive);
        provider.gate.add_permits(1);
        assert_eq!(ControlledProvider::next_start(&mut starts).await.0, background,
            "interactive priority preserves background progress");
        provider.gate.add_permits(1);
        for rx in [running_rx, interactive_rx, background_rx] {
            assert_eq!(rx.await.unwrap().status, InferenceStatus::Success);
        }
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();

        // C=2: two same-tier futures really overlap and start in FIFO order.
        let (provider, mut starts) = ControlledProvider::new();
        let (broker, handle) = Broker::with_runtime(provider.clone(), scheduling_domain(AdmissionController::new(2))).unwrap();
        assert_eq!(handle.capacity().pool, CapacityPool::Compute);
        assert_eq!(handle.capacity().value, Some(2));
        assert_eq!(handle.capacity().provenance, CapacityProvenance::Configured);
        let (normal_one, normal_one_rx) = submit(&handle, InferencePriority::Normal);
        let (normal_two, normal_two_rx) = submit(&handle, InferencePriority::Normal);
        let run = tokio::spawn(broker.run());
        let observed = [
            ControlledProvider::next_start(&mut starts).await,
            ControlledProvider::next_start(&mut starts).await,
        ];
        assert_eq!(
            observed.iter().map(|entry| entry.0).collect::<Vec<_>>(),
            vec![normal_one, normal_two]
        );
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 2);
        assert_eq!(handle.active_count(), 2);
        provider.gate.add_permits(2);
        assert_eq!(
            normal_one_rx.await.unwrap().status,
            InferenceStatus::Success
        );
        assert_eq!(
            normal_two_rx.await.unwrap().status,
            InferenceStatus::Success
        );
        let observer = handle.admission.clone();
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(observer.active_count(), 0);

        // C=0: work stays pending instead of receiving synthetic capacity failure.
        let (provider, mut starts) = ControlledProvider::new();
        let (broker, handle) = Broker::with_runtime(provider.clone(), scheduling_domain(AdmissionController::new(0))).unwrap();
        let (_, mut pending_rx) = submit(&handle, InferencePriority::Subject);
        let run = tokio::spawn(broker.run());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut pending_rx)
                .await
                .is_err()
        );
        assert!(starts.try_recv().is_err());
        assert_eq!(handle.active_count(), 0);
        handle.request_stop();
        let cancelled = tokio::time::timeout(Duration::from_secs(2), pending_rx).await.unwrap().unwrap();
        assert_eq!(cancelled.status, InferenceStatus::Cancelled);
        assert_eq!(cancelled.termination.kind, TerminationKind::NeverDispatched);
        tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
        assert!(starts.try_recv().is_err());
        assert_eq!(handle.active_count(), 0);

        // A host can stop after handlers queued work but before the original
        // broker runner starts. With real capacity available, its stopped
        // drain must record the original NeverDispatched receipt without
        // entering the provider, charging capacity or losing queue ownership.
        let (provider, mut starts) = ControlledProvider::new();
        let (broker, handle) = Broker::with_runtime(provider.clone(), scheduling_domain(AdmissionController::new(1))).unwrap();
        let request_id = EntityId::new();
        let payload = InferencePayload {
            system_prompt: String::new(),
            messages: vec![InferenceMessage::text("user", "queued before host admission")],
            max_tokens: Some(16), tools: vec![], native_options: BTreeMap::new(),
        };
        let receipt = Arc::new(RecordingReceipt {
            request_id, binding: handle.binding().clone(), payload: payload.clone(),
            results: Mutex::new(Vec::new()),
        });
        let (result_tx, result_rx) = oneshot::channel();
        handle.submit_recorded(InferenceRequest {
            request_id, agent_id: EntityId::new(), conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(), priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1), payload: payload.clone(), result_tx,
        }, receipt.clone()).unwrap();
        handle.request_stop();
        let run = tokio::spawn(broker.run());
        let cancelled = tokio::time::timeout(Duration::from_secs(2), result_rx).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
        assert_eq!(cancelled.request_id, request_id);
        assert_eq!(cancelled.status, InferenceStatus::Cancelled);
        assert_eq!(cancelled.termination.kind, TerminationKind::NeverDispatched);
        assert!(cancelled.effective.matches_seal(handle.binding(), &payload));
        assert!(starts.try_recv().is_err());
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 0);
        assert_eq!(handle.active_count(), 0);
        {
            let recorded = receipt.results.lock().unwrap();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].request_id, request_id);
            assert_eq!(recorded[0].termination.kind, TerminationKind::NeverDispatched);
        }

        // An owned provider future really panics after dispatch. Its original
        // receipt must still reach Unknown, keep C charged and let the runner
        // join, without admitting the pending request behind it.
        let (provider, mut starts) = ControlledProvider::new();
        provider.panic_next.store(true, Ordering::SeqCst);
        let (broker, handle) = Broker::with_runtime(provider.clone(), scheduling_domain(AdmissionController::new(1))).unwrap();
        let request_id = EntityId::new();
        let payload = InferencePayload {
            system_prompt: String::new(),
            messages: vec![InferenceMessage::text("user", "owned panic boundary")],
            max_tokens: Some(16), tools: vec![], native_options: BTreeMap::new(),
        };
        let receipt = Arc::new(RecordingReceipt {
            request_id, binding: handle.binding().clone(), payload: payload.clone(),
            results: Mutex::new(Vec::new()),
        });
        let (result_tx, result_rx) = oneshot::channel();
        handle.submit_recorded(InferenceRequest {
            request_id, agent_id: EntityId::new(), conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(), priority: InferencePriority::Subject,
            epoch: ControllerEpoch(1), payload: payload.clone(), result_tx,
        }, receipt.clone()).unwrap();
        let (_, mut pending_rx) = submit(&handle, InferencePriority::Low);
        let run = tokio::spawn(broker.run());
        assert_eq!(ControlledProvider::next_start(&mut starts).await.0, request_id);
        provider.gate.add_permits(1);
        let unknown = tokio::time::timeout(Duration::from_secs(2), result_rx).await.unwrap().unwrap();
        assert_eq!(unknown.request_id, request_id);
        assert_eq!(unknown.status, InferenceStatus::Failed);
        assert_eq!(unknown.termination.kind, TerminationKind::Unknown);
        assert!(unknown.effective.matches_seal(handle.binding(), &payload));
        assert_eq!(provider.active.load(Ordering::SeqCst), 0, "provider future must unwind its real local owner");
        assert_eq!(handle.active_count(), 1, "panic does not release remote debt");
        assert!(matches!(pending_rx.try_recv(), Err(oneshot::error::TryRecvError::Empty)));
        handle.request_stop();
        let cancelled = tokio::time::timeout(Duration::from_secs(2), pending_rx).await.unwrap().unwrap();
        assert_eq!(cancelled.status, InferenceStatus::Cancelled);
        assert_eq!(cancelled.termination.kind, TerminationKind::NeverDispatched);
        tokio::time::timeout(Duration::from_secs(2), run).await.unwrap().unwrap();
        assert_eq!(provider.active.load(Ordering::SeqCst), 0);
        assert_eq!(handle.active_count(), 1);
        assert!(starts.try_recv().is_err(), "no queued send or replay may follow the panic");
        let recorded = receipt.results.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].request_id, request_id);
        assert_eq!(recorded[0].termination.kind, TerminationKind::Unknown);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn frozen_local_wire_length_evidence_and_unknown_occupancy() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (wire_tx, wire_rx) = oneshot::channel();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut body_start = None;
            let mut body_length = 0_usize;
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "request ended before complete headers/body");
                bytes.extend_from_slice(&chunk[..read]);
                if body_start.is_none() {
                    if let Some(header_end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                        let start = header_end + 4;
                        let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                        body_length = headers
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse().ok())
                                    .flatten()
                            })
                            .unwrap();
                        body_start = Some(start);
                    }
                }
                if body_start.is_some_and(|start| bytes.len() >= start + body_length) {
                    break;
                }
            }
            let start = body_start.unwrap();
            let body: serde_json::Value =
                serde_json::from_slice(&bytes[start..start + body_length]).unwrap();
            wire_tx.send(body).unwrap();
            let raw = r#"{"id":"local-fixture","choices":[{"message":{"role":"assistant","content":"partial"},"finish_reason":"length"}],"usage":{"prompt_tokens":3,"completion_tokens":7}}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                raw.len(),
                raw
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });

        let provider = crate::local_provider::LocalModelProvider::new(format!("http://{address}"), "fixture-local".into());
        let (broker, handle) =
            Broker::with_local_provider(provider, 1).expect("the local provider binds");
        let binding = handle.binding().clone();
        let health = Arc::new(RecordingHealth::default());
        handle.set_health_observer(health.clone());
        let payload = InferencePayload {
            system_prompt: "fixture system".into(),
            messages: vec![InferenceMessage::text("user", "fixture input")],
            max_tokens: Some(7),
            tools: vec![],
            native_options: BTreeMap::from([
                ("temperature".into(), serde_json::json!(0.25)),
                ("top_k".into(), serde_json::json!(40)),
            ]),
        };
        let request_id = EntityId::new();
        let (result_tx, result_rx) = oneshot::channel();
        let run = tokio::spawn(broker.run());
        handle
            .submit(InferenceRequest {
                request_id,
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: binding.clone(),
                priority: InferencePriority::Subject,
                epoch: ControllerEpoch(1),
                payload: payload.clone(),
                result_tx,
            })
            .unwrap();

        let body = tokio::time::timeout(Duration::from_secs(2), wire_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(body["model"], "fixture-local");
        assert_eq!(body["temperature"], 0.25);
        assert_eq!(body["top_k"], 40);
        assert_eq!(body["max_tokens"], 7);
        server.await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), result_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.request_id, request_id);
        assert_eq!(result.status, InferenceStatus::Success);
        assert!(result.effective.matches_seal(&binding, &payload));
        assert_eq!(result.termination.kind, TerminationKind::ProviderTerminal);
        assert_eq!(result.termination.stop_reason.as_deref(), Some("length"));
        assert_eq!(result.termination.max_tokens, Some(7));
        assert_eq!(result.termination.output_tokens, Some(7));
        assert!(result.termination.length);
        assert_eq!(health.0.lock().unwrap()[0], (request_id, binding.clone(), crate::health::BindingUsability::Available));

        // A changed model is a different seal, never an in-place provider override.
        let mut mismatched = binding.clone();
        let ProviderBinding::Local { model, .. } = &mut mismatched else {
            unreachable!()
        };
        *model = "different-revision".into();
        let (result_tx, _) = oneshot::channel();
        let error = handle
            .submit(InferenceRequest {
                request_id: EntityId::new(),
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: mismatched,
                priority: InferencePriority::Subject,
                epoch: ControllerEpoch(1),
                payload: payload.clone(),
                result_tx,
            })
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("MODEL_PROVIDER_BINDING_MISMATCH")
        );

        // Claude's dated restriction is scoped to Claude, not the local wire above.
        let sampling = BTreeMap::from([("temperature".into(), serde_json::json!(1.0))]);
        let error =
            crate::provider::merge_native_options(&mut serde_json::json!({}), &sampling, true)
                .unwrap_err();
        assert_eq!(error.code(), WireErrorCode::ForbiddenSampling);

        // The fixture is gone. A refused connection carried nothing away, so it
        // holds no slot.
        let unknown_payload = InferencePayload {
            native_options: BTreeMap::new(),
            ..payload.clone()
        };
        let ask = || {
            let (result_tx, result_rx) = oneshot::channel();
            let request_id = EntityId::new();
            let receipt = Arc::new(RecordingReceipt {
                request_id,
                binding: binding.clone(),
                payload: unknown_payload.clone(),
                results: Mutex::new(Vec::new()),
            });
            handle
                .submit_recorded(InferenceRequest {
                    request_id,
                    agent_id: EntityId::new(),
                    conversation_id: EntityId::new(),
                    provider_binding: binding.clone(),
                    priority: InferencePriority::Subject,
                    epoch: ControllerEpoch(1),
                    payload: unknown_payload.clone(),
                    result_tx,
                }, receipt)
                .unwrap();
            tokio::time::timeout(Duration::from_secs(3), result_rx)
        };
        let refused = ask().await.unwrap().unwrap();
        assert_eq!(refused.status, InferenceStatus::Unavailable);
        assert_eq!(refused.termination.kind, TerminationKind::NeverDispatched);
        assert_eq!(handle.active_count(), 0);

        // An engine that took the request and hung up may still run it. That is
        // unknown and keeps C=1 charged; a later request cannot silently
        // acquire that physical slot.
        let listener = tokio::net::TcpListener::bind(address).await.unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let _ = socket.read(&mut [0_u8; 1024]).await;
            }
        });
        let unknown = ask().await.unwrap().unwrap();
        assert_eq!(unknown.status, InferenceStatus::Failed);
        assert_eq!(health.0.lock().unwrap().last().unwrap().2, crate::health::BindingUsability::Unknown);
        assert_eq!(unknown.termination.kind, TerminationKind::Unknown);
        assert!(unknown.effective.matches_seal(&binding, &unknown_payload));
        assert_eq!(handle.active_count(), 1);

        let (result_tx, mut queued_rx) = oneshot::channel();
        handle
            .submit(InferenceRequest {
                request_id: EntityId::new(),
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: binding,
                priority: InferencePriority::Low,
                epoch: ControllerEpoch(1),
                payload: unknown_payload,
                result_tx,
            })
            .unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut queued_rx)
                .await
                .is_err()
        );
        // This engine reports no load, so only time can end the debt. Without
        // that, one lost connection would silence the subject forever.
        let waited = tokio::time::Instant::now();
        let mut asked = None;
        for _ in 0..20 {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(60)).await;
            // The answer itself crosses a real socket, so it gets real time.
            tokio::time::resume();
            if let Ok(answer) = tokio::time::timeout(Duration::from_millis(500), &mut queued_rx).await {
                asked = Some(answer.unwrap());
                break;
            }
        }
        let asked = asked.expect("the lost connection still blocks the next request");
        assert_eq!(asked.termination.kind, TerminationKind::Unknown);
        assert!(waited.elapsed() >= Duration::from_secs(230));
        let observer = handle.clone();
        drop(handle);
        run.abort();
        let _ = run.await;
        assert_eq!(observer.active_count(), 1);
    }

    /// Feed one body exactly the way the provider readers do: split on `\n`,
    /// keep the terminator on every line.
    fn feed_body(decoder: &mut SseDecoder, body: &str) -> Vec<SseFrame> {
        let mut frames = Vec::new();
        let mut buffer: Vec<u8> = body.as_bytes().to_vec();
        while let Some(position) = buffer.iter().position(|byte| *byte == b'\n') {
            let line: Vec<u8> = buffer.drain(..=position).collect();
            frames.extend(
                decoder.feed_line(&String::from_utf8_lossy(&line)),
            );
        }
        if !buffer.is_empty() {
            frames.extend(decoder.feed_line(&String::from_utf8_lossy(&buffer)));
        }
        frames
    }

    /// PR132 regression: the callers feed newline-retaining lines, so the
    /// frame separator arrives as `"\n"` (LF) or `"\r\n"` (CRLF). A boundary
    /// check that trimmed only `\r` never saw a blank line: no frame, no
    /// event, no stop reason — a valid stream ended as an empty unknown
    /// outcome that still held its admission charge. Both line endings must
    /// decode, and a genuinely empty stream must stay honestly empty.
    #[tokio::test(flavor = "current_thread")]
    async fn sse_frame_boundary_decodes_newline_retained_provider_lines() {
        // Decoder level: the real OpenAI wire shape, newline-retaining LF.
        let openai_body = concat!(
            "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n",
            "\n",
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],",
            "\"usage\":{\"prompt_tokens\":11,\"completion_tokens\":7}}\n",
            "\n",
            "data: [DONE]\n",
            "\n",
        );
        let mut decoder = SseDecoder::new();
        let frames = feed_body(&mut decoder, openai_body);
        assert_eq!(frames.len(), 5, "newline-retained separators end frames");
        assert_eq!(frames[4].data, "[DONE]");
        let events: Vec<StreamEvent> = frames
            .iter()
            .map(parse_openai_frame)
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta { text: "Hel".into() },
                StreamEvent::TextDelta { text: "lo".into() },
                StreamEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: Some(11),
                        output_tokens: Some(7),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                    }
                },
                StreamEvent::MessageStop { stop_reason: "stop".into() },
            ],
            "events and stop reason decode from newline-retained lines"
        );

        // Decoder level: Anthropic event names over CRLF separators.
        let anthropic_body = concat!(
            "event: content_block_delta\r\n",
            "data: {\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\r\n",
            "\r\n",
            "event: message_delta\r\n",
            "data: {\"delta\":{\"stop_reason\":\"end_turn\"},",
            "\"usage\":{\"output_tokens\":4}}\r\n",
            "\r\n",
        );
        let mut decoder = SseDecoder::new();
        let frames = feed_body(&mut decoder, anthropic_body);
        assert_eq!(frames.len(), 2, "CRLF separators end frames");
        assert_eq!(frames[0].event.as_deref(), Some("content_block_delta"));
        assert_eq!(
            frames[0].data,
            "{\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}"
        );
        let events: Vec<StreamEvent> = frames
            .iter()
            .map(parse_anthropic_frame)
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .into_iter()
            .flatten()
            .collect();
        assert_eq!(
            events,
            vec![
                StreamEvent::TextDelta { text: "hi".into() },
                StreamEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: None,
                        output_tokens: Some(4),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                    }
                },
                StreamEvent::MessageStop { stop_reason: "end_turn".into() },
            ]
        );

        // A genuinely empty stream emits nothing; nothing is fabricated.
        let mut decoder = SseDecoder::new();
        assert_eq!(decoder.feed_line("\n"), None);
        assert_eq!(decoder.feed_line("\r\n"), None);
        assert_eq!(feed_body(&mut decoder, ": keepalive\n\n").len(), 0);

        // Broker level: the same SSE body over a real socket. Before the fix
        // this returned Success=false with an empty response, empty stop
        // reason and TerminationKind::Unknown while the charge stayed held.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let bodies = [
            openai_body.to_string(),
            // Keepalive comments only: a valid stream with no events.
            ": keepalive\n: keepalive\n\n".to_string(),
        ];
        let server = tokio::spawn(async move {
            for body in bodies {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut body_start = None;
                let mut body_length = 0_usize;
                loop {
                    let mut chunk = [0_u8; 1024];
                    let read = socket.read(&mut chunk).await.unwrap();
                    assert_ne!(read, 0, "request ended before complete headers/body");
                    bytes.extend_from_slice(&chunk[..read]);
                    if body_start.is_none() {
                        if let Some(header_end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
                            let start = header_end + 4;
                            let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                            body_length = headers
                                .lines()
                                .find_map(|line| {
                                    let (name, value) = line.split_once(':')?;
                                    name.eq_ignore_ascii_case("content-length")
                                        .then(|| value.trim().parse().ok())
                                        .flatten()
                                })
                                .unwrap();
                            body_start = Some(start);
                        }
                    }
                    if body_start.is_some_and(|start| bytes.len() >= start + body_length) {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
                socket.shutdown().await.unwrap();
            }
        });

        let provider = crate::local_provider::LocalModelProvider::new(
            format!("http://{address}"),
            "fixture-local".into(),
        );
        let (broker, handle) =
            Broker::with_local_provider(provider, 1).expect("the local provider binds");
        let binding = handle.binding().clone();
        let journal = RecordingJournal::new();
        let payload = InferencePayload {
            system_prompt: "fixture system".into(),
            messages: vec![InferenceMessage::text("user", "fixture input")],
            max_tokens: Some(16),
            tools: vec![],
            native_options: BTreeMap::new(),
        };
        let submit_stream = |payload: InferencePayload| {
            let request_id = EntityId::new();
            let (result_tx, result_rx) = oneshot::channel();
            handle
                .submit_stream(
                    BrokeredCall {
                        purpose: RequestPurpose::Subject,
                        request: InferenceRequest {
                            request_id,
                            agent_id: EntityId::new(),
                            conversation_id: EntityId::new(),
                            provider_binding: binding.clone(),
                            priority: InferencePriority::Subject,
                            epoch: ControllerEpoch(1),
                            payload,
                            result_tx,
                        },
                    },
                    StreamIdentity::default(),
                    Some(journal.clone()),
                    None,
                )
                .unwrap();
            (request_id, result_rx)
        };
        let run = tokio::spawn(broker.run());

        let (request_id, result_rx) = submit_stream(payload.clone());
        let result = tokio::time::timeout(Duration::from_secs(3), result_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.request_id, request_id);
        assert_eq!(result.status, InferenceStatus::Success);
        assert_eq!(result.termination.kind, TerminationKind::ProviderTerminal);
        assert_eq!(result.termination.stop_reason.as_deref(), Some("stop"));
        let response = result.response.expect("decoded frames assemble a response");
        assert_eq!(response.content, "Hello");
        assert_eq!(response.stop_reason, "stop");
        assert_eq!(
            response.usage,
            Some(TokenUsage {
                input_tokens: Some(11),
                output_tokens: Some(7),
                cache_read_tokens: None,
                cache_write_tokens: None,
            })
        );
        let evidence = result.stream.expect("a streamed call keeps its evidence");
        assert_eq!(evidence.events, 4);
        // Both deltas arrive inside one bounded batch, so the visible text
        // leaves as one chunk with that batch, not one chunk per delta.
        assert_eq!(evidence.public_chunks, 1);
        assert!(evidence.journaled);
        assert_eq!(
            journal.journaled_events(),
            vec![
                StreamEvent::TextDelta { text: "Hel".into() },
                StreamEvent::TextDelta { text: "lo".into() },
                StreamEvent::Usage {
                    usage: TokenUsage {
                        input_tokens: Some(11),
                        output_tokens: Some(7),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                    }
                },
                StreamEvent::MessageStop { stop_reason: "stop".into() },
            ],
            "the durable journal records the decoded wire, nothing else"
        );
        assert_eq!(
            journal.terminals.lock().expect("terminals poisoned").as_slice(),
            &[TerminationEvidence {
                kind: TerminationKind::ProviderTerminal,
                stop_reason: Some("stop".into()),
                max_tokens: Some(16),
                output_tokens: Some(7),
                length: false,
            }]
        );

        // An empty stream is not rescued by the boundary fix: no frames, no
        // events, an honest unknown outcome that keeps its charge.
        let (_, result_rx) = submit_stream(payload.clone());
        let result = tokio::time::timeout(Duration::from_secs(3), result_rx)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.status, InferenceStatus::Failed);
        assert_eq!(result.termination.kind, TerminationKind::Unknown);
        let response = result.response.expect("an empty stream keeps an empty response");
        assert!(response.content.is_empty(), "no fabricated content");
        assert!(response.stop_reason.is_empty(), "no fabricated stop reason");
        assert_eq!(response.usage, None);
        let evidence = result.stream.expect("a streamed call keeps its evidence");
        assert_eq!(evidence.events, 0);
        assert_eq!(evidence.public_chunks, 0);
        assert!(evidence.journaled);
        assert_eq!(
            journal.journaled_events().len(),
            4,
            "the empty stream journaled no event"
        );
        assert_eq!(journal.closed.load(Ordering::SeqCst), 2);
        assert_eq!(
            handle.active_count(),
            1,
            "the unknown outcome still holds its admission charge"
        );

        server.await.unwrap();
        drop(submit_stream);
        let observer = handle.clone();
        drop(handle);
        run.abort();
        let _ = run.await;
        assert_eq!(observer.active_count(), 1);
    }
    /// transport 可能在公开文本已经到达 reader surface 后丢失终态响应。
    /// 证据必须写明已观察到的输出，不能声称没有看到 provider 回答。
    #[tokio::test(flavor = "current_thread")]
    async fn a_stream_disconnect_after_public_text_reports_partial_output() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut body_start = None;
            let mut body_length = 0_usize;
            loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0, "request ended before complete headers/body");
                bytes.extend_from_slice(&chunk[..read]);
                if body_start.is_none()
                    && let Some(header_end) = bytes.windows(4).position(|w| w == b"\r\n\r\n")
                {
                    let start = header_end + 4;
                    let headers = String::from_utf8(bytes[..header_end].to_vec()).unwrap();
                    body_length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap();
                    body_start = Some(start);
                }
                if body_start.is_some_and(|start| bytes.len() >= start + body_length) {
                    break;
                }
            }
            let body = concat!(
                "data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"content\":\"partial public answer\"}}]}\n\n",
            );
            // 声明还有更多字节，然后不带 [DONE] 或 finish reason 关闭连接。
            // 这是终态响应丢失，不是 provider 的取消确认。
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                body.len() + 1024,
                body
            );
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        });

        let provider = crate::local_provider::LocalModelProvider::new(
            format!("http://{address}"),
            "fixture-local".into(),
        );
        let (broker, handle) = Broker::with_local_provider(provider, 1).unwrap();
        let binding = handle.binding().clone();
        let journal = RecordingJournal::new();
        let request_id = EntityId::new();
        let (result_tx, result_rx) = oneshot::channel();
        handle
            .submit_stream(
                BrokeredCall {
                    purpose: RequestPurpose::Subject,
                    request: InferenceRequest {
                        request_id,
                        agent_id: EntityId::new(),
                        conversation_id: EntityId::new(),
                        provider_binding: binding,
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
                },
                StreamIdentity::default(),
                Some(journal),
                Some(Arc::new(RecordingPublic::default())),
            )
            .unwrap();
        let run = tokio::spawn(broker.run());
        let result = tokio::time::timeout(Duration::from_secs(10), result_rx)
            .await
            .unwrap()
            .unwrap();

        assert!(result.response.is_none());
        assert_eq!(result.status, InferenceStatus::Failed);
        let text = result.unknown_outcome_evidence();
        let evidence = result.stream.unwrap();
        assert!(evidence.public_chunks > 0, "the delta reached the reader surface");
        assert!(text.contains("partial streamed output was observed, with no terminal response"), "{text}");
        assert!(text.contains(&format!("{} public text chunks", evidence.public_chunks)), "{text}");
        assert!(!text.contains("no provider answer was observed"), "{text}");

        server.await.unwrap();
        run.abort();
        let _ = run.await;
    }

    /// The reader surface a test watches.
    #[derive(Default)]
    struct RecordingPublic {
        chunks: Mutex<Vec<crate::stream::PublicTextChunk>>,
        terminals: Mutex<usize>,
    }

    impl crate::stream::PublicStreamSink for RecordingPublic {
        fn publish_text(
            &self,
            chunk: &crate::stream::PublicTextChunk,
        ) -> Result<(), crate::stream::StreamSinkError> {
            self.chunks.lock().expect("public chunks poisoned").push(chunk.clone());
            Ok(())
        }

        fn publish_terminal(
            &self,
            _request_id: EntityId,
            _terminal: &TerminationEvidence,
        ) -> Result<(), crate::stream::StreamSinkError> {
            *self.terminals.lock().expect("public terminals poisoned") += 1;
            Ok(())
        }
    }

    #[derive(Default)]
    struct EndedInMemory(Mutex<HashMap<EntityId, Vec<String>>>);

    impl crate::ended::EndedInferences for EndedInMemory {
        fn record(&self, ended: &[(EntityId, Vec<String>)]) -> anyhow::Result<()> {
            self.0.lock().unwrap().extend(ended.iter().cloned());
            Ok(())
        }
        fn evidence(&self, request_id: EntityId) -> anyhow::Result<Option<Vec<String>>> {
            Ok(self.0.lock().unwrap().get(&request_id).cloned())
        }
    }

    /// A receipt owner that only remembers what it was handed.
    struct RecordingReceipt {
        request_id: EntityId,
        binding: ProviderBinding,
        payload: InferencePayload,
        results: Mutex<Vec<InferenceResult>>,
    }

    impl InferenceRecoverySource for RecordingReceipt {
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
            Ok(self.results.lock().expect("receipt results poisoned").last().cloned())
        }
    }

    impl InferenceReceiptSink for RecordingReceipt {
        fn may_dispatch(&self) -> anyhow::Result<DispatchFence> {
            Ok(DispatchFence::Send)
        }

        fn record(&self, result: &InferenceResult) -> anyhow::Result<()> {
            self.results.lock().expect("receipt results poisoned").push(result.clone());
            Ok(())
        }
    }

    /// A streamed call reaches the reader surface AND the receipt owner —
    /// The stream is an additional ordered surface, never a
    /// replacement for the recorded result, and a control line never crosses
    /// into the reader's text.
    #[tokio::test(flavor = "current_thread")]
    async fn a_streamed_call_reaches_the_reader_surface_and_the_receipt_owner() {
        let (provider, mut starts) = ControlledProvider::new();
        let (broker, handle) = Broker::with_runtime(
            provider.clone(),
            default_domain(AdmissionController::new(1)),
        )
        .expect("the fixture binds");
        let binding = handle.binding().clone();
        let public = Arc::new(RecordingPublic::default());
        let journal = RecordingJournal::new();
        let request_id = EntityId::new();
        let payload = InferencePayload {
            system_prompt: "fixture system".into(),
            messages: vec![InferenceMessage::text("user", "fixture input")],
            max_tokens: Some(16),
            tools: vec![],
            native_options: BTreeMap::new(),
        };
        let receipt = Arc::new(RecordingReceipt {
            request_id,
            binding: binding.clone(),
            payload: payload.clone(),
            results: Mutex::new(Vec::new()),
        });
        let (result_tx, result_rx) = oneshot::channel();
        handle
            .submit_stream_recorded(
                InferenceRequest {
                    request_id,
                    agent_id: EntityId::new(),
                    conversation_id: EntityId::new(),
                    provider_binding: binding.clone(),
                    priority: InferencePriority::Subject,
                    epoch: ControllerEpoch(1),
                    payload,
                    result_tx,
                },
                StreamIdentity {
                    literal_content: false,
                    direct_content: false,
                    message_id: EntityId::new().to_string(),
                    part_id: "text/0".into(),
                    stream_id: request_id,
                    attempt_id: EntityId::new(),
                },
                Some(journal.clone()),
                Some(public.clone()),
                receipt.clone(),
            )
            .expect("the streamed submission is admitted");
        let run = tokio::spawn(broker.run());
        let started = ControlledProvider::next_start(&mut starts).await;
        assert_eq!(started.0, request_id);

        let result = tokio::time::timeout(Duration::from_secs(3), result_rx)
            .await
            .expect("the streamed call answers")
            .expect("the streamed call delivered its result");
        assert_eq!(result.request_id, request_id);
        assert_eq!(result.status, InferenceStatus::Success);

        // The reader surface saw the public text, in order, under the identity
        // the committed projection also uses.
        let chunks = public.chunks.lock().expect("public chunks poisoned").clone();
        assert!(!chunks.is_empty(), "the reader surface received nothing");
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.part_id == "text/0" && chunk.stream_id == request_id),
            "every chunk carries its part and stream identity"
        );
        let text: String = chunks.iter().map(|chunk| chunk.text.as_str()).collect();
        assert!(text.contains("第一段。"), "public text: {text}");
        assert!(
            !text.contains("[reply:private:12345]"),
            "a control line never reaches the reader surface: {text}"
        );

        // The durable journal saw the stream: ordered batches and a terminal.
        let journaled = journal.journaled_events();
        assert!(
            journaled.iter().any(|event| matches!(
                event,
                crate::stream::StreamEvent::TextDelta { text } if text.contains("第一段。")
            )),
            "the journal kept the public text"
        );
        assert_eq!(journal.closed.load(Ordering::SeqCst), 1, "the stream was closed");

        // The receipt owner received the terminal result: a streamed call is
        // still a recorded call.
        let recorded = receipt.results.lock().expect("receipt results poisoned").clone();
        assert_eq!(recorded.len(), 1, "the receipt owner recorded the result");
        assert_eq!(recorded[0].request_id, request_id);

        drop(handle);
        run.abort();
        let _ = run.await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_enforceable_external_reservation_limits_real_dispatch() {
        use crate::resource::ExternalClientUsage;

        let submit = |handle: &BrokerHandle| {
            let request_id = EntityId::new();
            let (result_tx, result_rx) = oneshot::channel();
            handle
                .submit(InferenceRequest {
                    request_id,
                    agent_id: EntityId::new(),
                    conversation_id: EntityId::new(),
                    provider_binding: handle.binding().clone(),
                    priority: InferencePriority::Normal,
                    epoch: ControllerEpoch(1),
                    payload: InferencePayload {
                        system_prompt: String::new(),
                        messages: vec![InferenceMessage::text("user", "external reservation fixture")],
                        max_tokens: Some(16),
                        tools: vec![],
                        native_options: BTreeMap::new(),
                    },
                    result_tx,
                })
                .unwrap();
            (request_id, result_rx)
        };

        // C=2 plus one enforceable external unit: only one local request may
        // enter the provider, and the diagnostic figure must equal what the
        // dispatch path enforces.
        let (provider, mut starts) = ControlledProvider::new();
        let domain = default_domain(AdmissionController::new(2));
        let (broker, handle) = Broker::with_runtime(provider.clone(), Arc::clone(&domain)).unwrap();
        domain.register_external_client(ExternalClientUsage {
            client_ref: "ext-1".into(),
            units: 1,
            enforceable: true,
            evidence: None,
        });
        assert_eq!(
            domain.effective_compute_capacity().value,
            Some(1),
            "the diagnostic capacity shows the one remaining local slot"
        );
        let (first, first_rx) = submit(&handle);
        let (second, second_rx) = submit(&handle);
        let run = tokio::spawn(broker.run());
        let observed = ControlledProvider::next_start(&mut starts).await;
        assert_eq!(observed.0, first);
        assert_eq!(handle.active_count(), 1);
        assert_eq!(
            domain.effective_compute_capacity().value,
            Some(0),
            "while the local slot is occupied nothing else may enter"
        );
        // The second local request stays queued: the provider is not entered
        // a second time even though its configured capacity is 2.
        assert!(
            tokio::time::timeout(Duration::from_millis(200), starts.recv())
                .await
                .is_err(),
            "the external reservation kept the second request out of the provider"
        );
        // Releasing the first request lets the queued one through: the
        // reservation bound concurrency, not request identity.
        provider.gate.add_permits(1);
        assert_eq!(first_rx.await.unwrap().status, InferenceStatus::Success);
        let observed = ControlledProvider::next_start(&mut starts).await;
        assert_eq!(observed.0, second);
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 1);
        provider.gate.add_permits(1);
        assert_eq!(second_rx.await.unwrap().status, InferenceStatus::Success);
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn an_external_reservation_release_resumes_queued_dispatch() {
        use crate::resource::ExternalClientUsage;

        // C=1 plus one enforceable external unit: nothing local may dispatch;
        // releasing the reservation must wake the queued request.
        let (provider, mut starts) = ControlledProvider::new();
        let domain = default_domain(AdmissionController::new(1));
        let (broker, handle) = Broker::with_runtime(provider.clone(), Arc::clone(&domain)).unwrap();
        domain.register_external_client(ExternalClientUsage {
            client_ref: "ext-1".into(),
            units: 1,
            enforceable: true,
            evidence: None,
        });
        assert_eq!(domain.effective_compute_capacity().value, Some(0));
        let request_id = EntityId::new();
        let (result_tx, result_rx) = oneshot::channel();
        handle
            .submit(InferenceRequest {
                request_id,
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: handle.binding().clone(),
                priority: InferencePriority::Normal,
                epoch: ControllerEpoch(1),
                payload: InferencePayload {
                    system_prompt: String::new(),
                    messages: vec![InferenceMessage::text("user", "resume after release fixture")],
                    max_tokens: Some(16),
                    tools: vec![],
                    native_options: BTreeMap::new(),
                },
                result_tx,
            })
            .unwrap();
        let run = tokio::spawn(broker.run());
        assert!(
            tokio::time::timeout(Duration::from_millis(200), starts.recv())
                .await
                .is_err(),
            "the full reservation blocks every local request"
        );
        // The reservation is released; the queued request must be dispatched
        // without a second submission.
        assert!(domain.release_external_client("ext-1"));
        assert_eq!(domain.effective_compute_capacity().value, Some(1));
        let observed = ControlledProvider::next_start(&mut starts).await;
        assert_eq!(observed.0, request_id);
        provider.gate.add_permits(1);
        assert_eq!(result_rx.await.unwrap().status, InferenceStatus::Success);
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run)
            .await
            .unwrap()
            .unwrap();
    }

    #[test]
    fn parse_broker_max_concurrent_validates_configured_and_nominal_budgets() {
        let nominal = parse_broker_max_concurrent(None).unwrap();
        assert_eq!(nominal.capacity().value, Some(crate::admission::NOMINAL_FLOWS));
        assert_eq!(nominal.capacity().provenance, crate::admission::CapacityProvenance::Estimated);

        let c1 = parse_broker_max_concurrent(Some("1")).unwrap();
        assert_eq!(c1.capacity().value, Some(1));
        assert_eq!(c1.capacity().provenance, crate::admission::CapacityProvenance::Configured);

        let c4 = parse_broker_max_concurrent(Some(" 4 ")).unwrap();
        assert_eq!(c4.capacity().value, Some(4));
        assert_eq!(c4.capacity().provenance, crate::admission::CapacityProvenance::Configured);

        assert!(parse_broker_max_concurrent(Some("0")).is_err());
        assert!(parse_broker_max_concurrent(Some("")).is_err());
        assert!(parse_broker_max_concurrent(Some("abc")).is_err());
    }

    #[test]
    fn parse_local_vision_caps_requires_explicit_positive_values() {
        assert_eq!(parse_local_vision_caps_from(None, None, None, Some(409600)).unwrap(), None);
        let fallback = parse_local_vision_caps_from(Some("28"), None, None, Some(409600))
            .unwrap()
            .unwrap();
        assert_eq!(
            fallback,
            ProviderVisionCaps {
                max_image_context: 409600,
                patch_px: 28,
                max_images_per_request: Some(5),
                video_clip_frames: None,
            }
        );
        let explicit = parse_local_vision_caps_from(Some("28"), Some("65536"), Some("3"), Some(409600))
            .unwrap()
            .unwrap();
        assert_eq!(
            explicit,
            ProviderVisionCaps {
                max_image_context: 65536,
                patch_px: 28,
                max_images_per_request: Some(3),
                video_clip_frames: None,
            }
        );
        let unlimited = parse_local_vision_caps_from(Some("28"), Some("65536"), Some("0"), Some(409600))
            .unwrap()
            .unwrap();
        assert_eq!(unlimited.max_images_per_request, None);
        assert!(parse_local_vision_caps_from(Some("0"), None, None, Some(409600)).is_err());
        assert!(parse_local_vision_caps_from(None, Some("65536"), None, Some(409600)).is_err());
        assert!(parse_local_vision_caps_from(Some("28"), Some("65536"), Some("-1"), Some(409600)).is_err());

        assert_eq!(clamp_local_max_context_from(Some(409600), None).unwrap(), Some(409600));
        assert_eq!(clamp_local_max_context_from(Some(409600), Some("131072")).unwrap(), Some(131072));
        assert_eq!(clamp_local_max_context_from(Some(65536), Some("131072")).unwrap(), Some(65536));
        assert_eq!(clamp_local_max_context_from(None, Some("131072")).unwrap(), Some(131072));
        assert!(clamp_local_max_context_from(Some(409600), Some("0")).is_err());
        assert!(clamp_local_max_context_from(Some(409600), Some("bad")).is_err());
    }

    #[test]
    fn local_limits_follow_the_selected_endpoint_and_model() -> Result<()> {
        use crate::local_provider::LocalModelProvider;
        let local = LocalModelProvider::new("http://localhost:8000/".into(), "selected".into());
        let apply = |binding, limit| {
            let mut caps = ProviderCapabilities { binding, max_context_tokens: Some(limit), vision: None };
            apply_local_limits(&mut caps, |key| Some(match key {
                "SHENKO_LOCAL_MODEL_URL" => "http://localhost:8000",
                "SHENKO_LOCAL_MODEL" => "selected",
                "SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS" => "220000",
                "SHENKO_LOCAL_MODEL_VISION_PATCH_PX" => "14",
                _ => return None,
            }.to_owned()))?;
            Ok::<_, anyhow::Error>(caps)
        };
        let caps = apply(local.binding(), 65_536)?;
        assert_eq!(caps.max_context_tokens, Some(65_536));
        assert_eq!(caps.vision.unwrap().max_image_context, 65_536);
        let mut profile = local.profile().clone();
        profile.backend_family = crate::profile::BackendFamily::Vllm;
        profile.transport = crate::profile::TransportKind::Stdio;
        let caps = apply(profile.binding(), 262_144)?;
        assert_eq!(caps.max_context_tokens, Some(220_000));
        assert_eq!(caps.vision, None);
        let other = apply(profile.with_model("other").binding(), 262_144)?;
        assert_eq!(other.max_context_tokens, Some(262_144));
        assert_eq!(other.vision, None);
        Ok(())
    }

    #[test]
    fn local_limits_reach_default_model_profiles_and_direct_local_bindings() -> Result<()> {
        use crate::local_provider::LocalModelProvider;
        // from_env without SHENKO_LOCAL_MODEL seals DEFAULT_MODEL into the
        // provider; with_compat then presents it as a profile envelope. The
        // local context ceiling must still clamp it.
        let local = LocalModelProvider::new(
            "http://localhost:8000".into(),
            crate::local_provider::DEFAULT_MODEL.to_string(),
        );
        let profile = local.profile().clone();
        let mut caps = ProviderCapabilities {
            binding: profile.binding(),
            max_context_tokens: Some(262_144),
            vision: None,
        };
        apply_local_limits(&mut caps, |key| Some(match key {
            "SHENKO_LOCAL_MODEL_URL" => "http://localhost:8000",
            "SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS" => "220000",
            _ => return None,
        }.to_owned()))?;
        assert_eq!(caps.max_context_tokens, Some(220_000));
        // The same profile behind a different endpoint keeps its own limits.
        let mut caps = ProviderCapabilities {
            binding: profile.binding(),
            max_context_tokens: Some(262_144),
            vision: None,
        };
        apply_local_limits(&mut caps, |key| Some(match key {
            "SHENKO_LOCAL_MODEL_URL" => "http://remote:9999",
            "SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS" => "220000",
            _ => return None,
        }.to_owned()))?;
        assert_eq!(caps.max_context_tokens, Some(262_144));
        assert_eq!(caps.vision, None);
        // A directly constructed local binding declares the local runtime
        // itself. Without the URL variable its known limit still narrows and
        // its declared vision still receives the default image count.
        let binding = ProviderBinding::Local {
            base_url: "http://localhost:8000".into(),
            model: "fixture".into(),
            allow_invalid_certs: false,
            serializer_revision: 1,
            default_max_tokens: 4096,
            request_timeout_ms: None,
        };
        let mut caps = ProviderCapabilities {
            binding,
            max_context_tokens: Some(65_536),
            vision: Some(ProviderVisionCaps {
                max_image_context: 32_768,
                patch_px: 28,
                max_images_per_request: None,
                video_clip_frames: None,
            }),
        };
        apply_local_limits(&mut caps, |key| match key {
            "SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS" => Some("220000".into()),
            _ => None,
        })?;
        assert_eq!(caps.max_context_tokens, Some(65_536));
        let vision = caps.vision.unwrap();
        assert_eq!(vision.max_image_context, 32_768);
        assert_eq!(vision.max_images_per_request, Some(5));
        Ok(())
    }

    #[tokio::test]
    async fn alias_mapped_unknown_debt_releases_via_domain_runtime_without_touching_isolated_domain() -> Result<()> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                tokio::spawn(async move {
                    let mut buf = [0u8; 8192];
                    let Ok(n) = socket.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let (status, content_type, body) = if first_line.starts_with("GET /metrics ") {
                        (
                            "200 OK",
                            "text/plain; version=0.0.4",
                            concat!(
                                "vllm:num_requests_running{model_name=\"model-b\",engine=\"0\"} 0.0\n",
                                "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0\n",
                            ),
                        )
                    } else if first_line.starts_with("GET /v1/models ") {
                        (
                            "200 OK",
                            "application/json",
                            r#"{"object":"list","data":[{"id":"model-b"}]}"#,
                        )
                    } else if first_line.starts_with("POST /v1/chat/completions ") {
                        (
                            "200 OK",
                            "application/json",
                            r#"{"id":"chat-1","choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":4,"completion_tokens":2}}"#,
                        )
                    } else {
                        ("404 Not Found", "text/plain", "not found")
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let provider = crate::local_provider::LocalModelProvider::new(
            format!("http://{addr}"),
            "model-b".into(),
        );
        let (broker, handle) = Broker::with_local_provider(provider, 1)?;
        let primary_domain = handle.domain().identity().domain_id;
        handle.domains().bind_recovery_origin("https://legacy-alias.example:8446", &primary_domain)?;
        handle.domains().bind_recovery_origin("https://isolated-host.example:8446", "magpie-step-5")?;

        let legacy_payload = InferencePayload {
            system_prompt: String::new(),
            messages: vec![InferenceMessage::text("user", "old")],
            max_tokens: Some(16),
            tools: vec![],
            native_options: BTreeMap::new(),
        };
        let alias_debt_id = EntityId::new();
        let alias_source = Arc::new(RecordingReceipt {
            request_id: alias_debt_id,
            binding: ProviderBinding::Local {
                base_url: "https://legacy-alias.example:8446".into(),
                model: "model-a".into(),
                allow_invalid_certs: false,
                serializer_revision: 5,
                default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
                request_timeout_ms: None,
            },
            payload: legacy_payload.clone(),
            results: Mutex::new(Vec::new()),
        });
        let isolated_debt_id = EntityId::new();
        let isolated_source = Arc::new(RecordingReceipt {
            request_id: isolated_debt_id,
            binding: ProviderBinding::Local {
                base_url: "https://isolated-host.example:8446".into(),
                model: "model-a".into(),
                allow_invalid_certs: false,
                serializer_revision: 5,
                default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
                request_timeout_ms: None,
            },
            payload: legacy_payload,
            results: Mutex::new(Vec::new()),
        });
        handle.register_recovered(alias_source)?;
        handle.register_recovered(isolated_source)?;
        assert_eq!(handle.domain().quarantined_debt().len(), 1);

        let fresh_id = EntityId::new();
        let (result_tx, result_rx) = oneshot::channel();
        handle.submit(InferenceRequest {
            request_id: fresh_id,
            agent_id: EntityId::new(),
            conversation_id: EntityId::new(),
            provider_binding: handle.binding().clone(),
            priority: InferencePriority::Normal,
            epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: String::new(),
                messages: vec![InferenceMessage::text("user", "fresh after idle release")],
                max_tokens: Some(16),
                tools: vec![],
                native_options: BTreeMap::new(),
            },
            result_tx,
        })?;

        let run = tokio::spawn(broker.run());
        let fresh = tokio::time::timeout(Duration::from_secs(5), result_rx)
            .await
            .expect("alias-mapped debt should release via domain runtime so fresh work runs")?;
        assert_eq!(fresh.status, InferenceStatus::Success);
        assert_eq!(handle.domain().quarantined_debt().len(), 0);

        let handoff = handle.quiesce_for_handoff().await?;
        let requests = handoff["requests"].as_array().expect("handoff requests");
        let alias_entry = requests
            .iter()
            .find(|r| r["request_id"].as_str() == Some(&alias_debt_id.to_string()))
            .expect("alias debt must remain recorded as unknown");
        assert_eq!(alias_entry["state"], serde_json::json!("unknown"));
        assert_eq!(alias_entry["charged"], serde_json::json!(false));
        let evidence = alias_entry["idle_compute_evidence"]
            .as_array()
            .expect("alias debt should carry idle_compute_evidence");
        assert!(evidence.iter().any(|v| v.as_str().is_some_and(|s| s.contains("/v1/models") && s.contains("model-a"))));

        let isolated_entry = requests
            .iter()
            .find(|r| r["request_id"].as_str() == Some(&isolated_debt_id.to_string()))
            .expect("isolated domain debt must remain recorded");
        assert_eq!(isolated_entry["state"], serde_json::json!("unknown"));
        assert_eq!(isolated_entry["charged"], serde_json::json!(true));
        assert!(isolated_entry["idle_compute_evidence"].is_null());

        handle.request_stop();
        tokio::time::timeout(Duration::from_secs(3), run).await??;
        server.abort();
        Ok(())
    }

    /// Two models share an engine that runs three requests, one of them of
    /// model `a`: of five debts only three can still run, and one of `a`.
    #[test]
    fn debts_of_all_models_together_are_bounded_by_the_engines_requests() {
        let binding = crate::local_provider::LocalModelProvider::new("http://127.0.0.1:9".into(), "a".into()).binding();
        let debts = |count: usize| (0..count).map(|_| {
            let request_id = EntityId::new();
            let payload = InferencePayload {
                system_prompt: String::new(), messages: vec![], max_tokens: None, tools: vec![], native_options: BTreeMap::new(),
            };
            let source = RecordingReceipt { request_id, binding: binding.clone(), payload, results: Mutex::new(Vec::new()) };
            (request_id, Arc::new(source) as Arc<dyn InferenceRecoverySource>)
        }).collect::<Debts>();
        let load = |in_flight| crate::capability::EngineLoad { in_flight, engine_in_flight: 3, samples: vec![] };
        assert_eq!(ended_debts(vec![(load(1), debts(2)), (load(3), debts(3))]).len(), 2);
        assert_eq!(ended_debts(vec![(load(0), debts(2))]).len(), 2);
        assert!(ended_debts(vec![(load(3), debts(3))]).is_empty());
    }

    #[tokio::test]
    async fn unknown_debt_is_bounded_by_what_every_endpoint_of_the_domain_runs() -> Result<()> {
        use std::sync::atomic::AtomicBool;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        async fn spawn_metrics_server(busy: Arc<AtomicBool>) -> Result<(String, tokio::task::JoinHandle<()>)> {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let handle = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let busy = Arc::clone(&busy);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let Ok(n) = socket.read(&mut buf).await else { return };
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let first_line = req.lines().next().unwrap_or("");
                        let running = u8::from(busy.load(Ordering::Acquire));
                        let (content_type, body) = if first_line.starts_with("GET /metrics ") {
                            (
                                "text/plain; version=0.0.4",
                                format!(
                                    "vllm:num_requests_running{{model_name=\"model-b\",engine=\"0\"}} {running}.0\nvllm:num_requests_waiting{{model_name=\"model-b\",engine=\"0\"}} 0.0\n"
                                ),
                            )
                        } else {
                            (
                                "application/json",
                                r#"{"object":"list","data":[{"id":"model-b"}]}"#.to_owned(),
                            )
                        };
                        let resp = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    });
                }
            });
            Ok((format!("http://{addr}"), handle))
        }

        let busy_a = Arc::new(AtomicBool::new(false));
        let busy_b = Arc::new(AtomicBool::new(true));
        let (url_a, srv_a) = spawn_metrics_server(Arc::clone(&busy_a)).await?;
        let (url_b, srv_b) = spawn_metrics_server(Arc::clone(&busy_b)).await?;

        let domain = default_domain(AdmissionController::new(1));
        let domain_id = domain.identity().domain_id;
        let registry = Arc::new(ProviderRegistry::new());
        let rt_a = Arc::new(crate::native_provider::NativeBackendProvider::new(
            crate::profile::native_backends::vllm(&url_a, "model-b", &domain_id),
            None,
        )?);
        let mut prof_b = crate::profile::native_backends::vllm(&url_b, "model-b", &domain_id);
        prof_b.profile_id = "native.vllm.replica2".into();
        let rt_b = Arc::new(crate::native_provider::NativeBackendProvider::new(prof_b, None)?);
        registry.install(rt_a);
        registry.install(rt_b);

        let (broker, handle) = Broker::with_registry(Arc::clone(&registry), Arc::clone(&domain))?;
        let ended: Arc<EndedInMemory> = Arc::default();
        handle.set_ended_inferences(ended.clone());
        handle.domains().bind_recovery_origin("https://old-shared.example:8446", &domain_id)?;
        let shared_payload = InferencePayload {
            system_prompt: String::new(),
            messages: vec![InferenceMessage::text("user", "old")],
            max_tokens: Some(16),
            tools: vec![],
            native_options: BTreeMap::new(),
        };
        let alias_debt_id = EntityId::new();
        handle.register_recovered(Arc::new(RecordingReceipt {
            request_id: alias_debt_id,
            binding: ProviderBinding::Local {
                base_url: "https://old-shared.example:8446".into(),
                model: "model-a".into(),
                allow_invalid_certs: false,
                serializer_revision: 5,
                default_max_tokens: crate::request::DEFAULT_MAX_TOKENS,
                request_timeout_ms: None,
            },
            payload: shared_payload.clone(),
            results: Mutex::new(Vec::new()),
        }))?;
        let exact_debt_id = EntityId::new();
        let exact_binding = handle.binding().with_model("model-a")?;
        handle.register_recovered(Arc::new(RecordingReceipt {
            request_id: exact_debt_id,
            binding: exact_binding.clone(),
            payload: shared_payload.clone(),
            results: Mutex::new(Vec::new()),
        }))?;

        let run = tokio::spawn(broker.run());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(domain.quarantined_debt().len(), 1, "one running request can be only one of the two debts");

        // Flip second endpoint to idle; the next periodic check (2s) must release it.
        busy_b.store(false, Ordering::Release);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while !domain.quarantined_debt().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(domain.quarantined_debt().len(), 0, "all endpoints idle must release the domain debt");

        // The next process restores the same request without a result.
        let next_domain = default_domain(AdmissionController::new(1));
        let (_next_broker, restarted) = Broker::with_registry(registry, Arc::clone(&next_domain))?;
        restarted.set_ended_inferences(ended);
        restarted.register_recovered(Arc::new(RecordingReceipt {
            request_id: exact_debt_id, binding: exact_binding, payload: shared_payload, results: Mutex::new(Vec::new()),
        }))?;
        assert_eq!(next_domain.quarantined_debt().len(), 0, "an ended request must not hold compute after a restart");

        handle.request_stop();
        tokio::time::timeout(Duration::from_secs(3), run).await??;
        srv_a.abort();
        srv_b.abort();
        Ok(())
    }

    #[test]
    fn broker_kv_capacity_and_block_size_config_unlock_admission_and_reject_invalid() -> Result<()> {
        use crate::admission::CapacityProvenance;
        use crate::capability::{
            BackendCapabilitySnapshot, CapacityEntry, CapacityUnit, PROBE_BODY_KEY,
        };

        assert_eq!(parse_broker_kv_capacity_tokens(None)?, None);
        assert_eq!(parse_broker_kv_capacity_tokens(Some(" 1422832 "))?, Some(1_422_832));
        assert!(parse_broker_kv_capacity_tokens(Some("0")).is_err());
        assert!(parse_broker_kv_capacity_tokens(Some("")).is_err());
        assert!(parse_broker_kv_capacity_tokens(Some("abc")).is_err());

        assert_eq!(parse_broker_kv_block_size(None)?, None);
        assert_eq!(parse_broker_kv_block_size(Some(" 16 "))?, Some(16));
        assert!(parse_broker_kv_block_size(Some("0")).is_err());
        assert!(parse_broker_kv_block_size(Some("-4")).is_err());

        // Explicit SHENKO_BROKER_KV_CAPACITY_TOKENS lifts capacity_unknown(), disables cautious start,
        // allows concurrent admission (active >= 1), and survives probes that report no KV capacity.
        let domain = default_domain(AdmissionController::new(2));
        domain.apply_kv_capacity(Some(1_422_832), CapacityProvenance::Configured);
        let (mut broker, handle) = Broker::with_runtime(Arc::new(OfflineRuntime), Arc::clone(&domain))?;
        broker.explicit_kv_capacity_tokens = true;

        let diag = handle.capacity_diagnostics();
        assert_eq!(diag[0].kv_capacity.value, Some(1_422_832));
        assert_eq!(diag[0].kv_capacity.provenance, CapacityProvenance::Configured);
        assert!(!diag[0].cautious_start.active);

        let g1 = domain.try_admit().expect("first slot admitted");
        let g2 = domain.try_admit().expect("second concurrent slot admitted without cautious cap");
        drop((g1, g2));

        let unknown_kv_snapshot = BackendCapabilitySnapshot {
            capability_id: "fixture/1".into(),
            provider_implementation_digest: "fixture".into(),
            backend_family: crate::profile::BackendFamily::OpenAiCompatible,
            backend_build: None,
            transport: crate::profile::TransportKind::HttpJson,
            configuration_digest: None,
            engine_incarnation: None,
            model_fingerprint: None,
            tokenizer_fingerprint: None,
            template_fingerprint: None,
            toolset_digest: None,
            operations: Vec::new(),
            capacities: vec![CapacityEntry {
                pool: CapacityPool::ContextKv,
                unit: CapacityUnit::Tokens,
                value: None,
                provenance: CapacityProvenance::Unknown,
            }],
            raw_evidence: vec![serde_json::json!({
                PROBE_BODY_KEY: {
                    "retained_lines": ["onecat_kv_cache_blocks_total{model=\"qwen\"} 1000"]
                }
            })],
        };
        broker.adopt_capabilities(&unknown_kv_snapshot);
        assert_eq!(domain.kv().capacity_units, Some(1_422_832), "unknown probe must not clear explicit Configured KV");

        // Without SHENKO_BROKER_KV_CAPACITY_TOKENS, SHENKO_BROKER_KV_BLOCK_SIZE combines with
        // matching `onecat_kv_cache_blocks_total` during adopt_capabilities (foreign model ignored,
        // unset block_size never guesses).
        let domain_blocks = default_domain(AdmissionController::new(2));
        let large_provider = crate::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:8000".into(),
            "large".into(),
        );
        let (mut broker_blocks, _) = Broker::with_runtime(Arc::new(large_provider), Arc::clone(&domain_blocks))?;
        let foreign_blocks_snapshot = BackendCapabilitySnapshot {
            raw_evidence: vec![serde_json::json!({
                PROBE_BODY_KEY: {
                    "retained_lines": ["onecat_kv_cache_blocks_total{model=\"small\"} 1000"]
                }
            })],
            ..unknown_kv_snapshot.clone()
        };
        broker_blocks.configured_kv_block_size = Some(16);
        broker_blocks.adopt_capabilities(&foreign_blocks_snapshot);
        assert_eq!(domain_blocks.kv().capacity_units, None, "foreign model block metric must not apply to bound model");

        let matching_blocks_snapshot = BackendCapabilitySnapshot {
            raw_evidence: vec![serde_json::json!({
                PROBE_BODY_KEY: {
                    "retained_lines": ["onecat_kv_cache_blocks_total{model=\"large\"} 1000"]
                }
            })],
            ..unknown_kv_snapshot
        };
        broker_blocks.configured_kv_block_size = None;
        broker_blocks.adopt_capabilities(&matching_blocks_snapshot);
        assert_eq!(domain_blocks.kv().capacity_units, None, "unset block_size must never guess");
        broker_blocks.configured_kv_block_size = Some(16);
        broker_blocks.adopt_capabilities(&matching_blocks_snapshot);
        assert_eq!(domain_blocks.kv().capacity_units, Some(16_000));
        assert_eq!(domain_blocks.kv().provenance, CapacityProvenance::Configured);
        Ok(())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn kv_capacity_discovery_notifies_budget_changed_and_wakes_cautious_queued_request() -> Result<()> {
        use crate::admission::CapacityProvenance;

        // C=2 with Unknown KV starts cautiously (max 1 concurrent request). Request 1 occupies
        // the cautious slot while Request 2 queues; adopting Configured KV wakes Request 2 immediately.
        let (provider, mut starts) = ControlledProvider::new();
        let domain = default_domain(AdmissionController::new(2));
        let (broker, handle) = Broker::with_runtime(provider.clone(), Arc::clone(&domain))?;
        let run = tokio::spawn(broker.run());

        let first = EntityId::new();
        let (first_tx, first_rx) = oneshot::channel();
        let second = EntityId::new();
        let (second_tx, second_rx) = oneshot::channel();
        for (request_id, result_tx) in [(first, first_tx), (second, second_tx)] {
            handle.submit(InferenceRequest {
                request_id,
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: handle.binding().clone(),
                priority: InferencePriority::Normal,
                epoch: ControllerEpoch(1),
                payload: InferencePayload {
                    system_prompt: String::new(),
                    messages: vec![InferenceMessage::text("user", "cautious wake fixture")],
                    max_tokens: Some(16),
                    tools: vec![],
                    native_options: BTreeMap::new(),
                },
                result_tx,
            })?;
        }

        let observed_first = ControlledProvider::next_start(&mut starts).await;
        assert_eq!(observed_first.0, first);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), starts.recv())
                .await
                .is_err(),
            "cautious start (unknown KV) must hold second request while first is active"
        );

        // Adopting Configured KV capacity fires domain.budget_changed() and wakes the queued request
        // while the first request is still in flight.
        assert!(domain.apply_kv_capacity(Some(1_422_832), CapacityProvenance::Configured));
        let observed_second = tokio::time::timeout(Duration::from_secs(2), ControlledProvider::next_start(&mut starts))
            .await
            .expect("applying Configured KV capacity must wake the queued request immediately");
        assert_eq!(observed_second.0, second);
        assert_eq!(provider.max_active.load(Ordering::SeqCst), 2);

        provider.gate.add_permits(2);
        assert_eq!(first_rx.await?.status, InferenceStatus::Success);
        assert_eq!(second_rx.await?.status, InferenceStatus::Success);
        drop(handle);
        tokio::time::timeout(Duration::from_secs(2), run).await??;
        Ok(())
    }
}
