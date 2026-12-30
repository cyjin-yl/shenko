//! Backend capability snapshots.
//!
//! A snapshot records what one backend binding actually showed. Four facts
//! stay apart: the implementation exists, an entry point can be called, the
//! deployment enabled it, and one request actually took effect. Only the last
//! two are evidence of a native guarantee; an accepted request whose field the
//! backend ignored is not a success.
//!
//! Every operation carries the evidence it was classified from. An operation
//! that was never probed stays `Unknown` with the reason, never `Available`.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::admission::{CapacityPool, CapacityProvenance};
use crate::profile::{BackendFamily, ProviderProfile, TransportKind};

/// 模型资格只依赖配置绑定的目录证据；资源发现另读引擎与 KV 遥测。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeScope {
    ModelMetadata,
    Full,
}

/// Whether one operation can be used on this binding and deployment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationAvailability {
    Available,
    RequiresConfiguration,
    Unsupported,
    Unknown,
}

/// How strong the promise behind an operation is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Guarantee {
    /// A hint the backend may honour; no residency or slot guarantee.
    Advisory,
    /// The backend applies it when it can, with no proof of exclusivity.
    BestEffort,
    /// The backend acknowledged the operation.
    Acknowledged,
    /// The backend reserved the resource for this caller.
    Reserved,
}

/// The scope an operation actually acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationScope {
    Request,
    Conversation,
    Engine,
    DevicePool,
}

/// The unit a capacity is expressed in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityUnit {
    Requests,
    Tokens,
    Bytes,
    Slots,
}

/// One operation of one backend binding, with the evidence behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationDeclaration {
    pub name: String,
    pub availability: OperationAvailability,
    pub scope: OperationScope,
    pub guarantee: Guarantee,
    /// The native namespace this operation belongs to, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_namespace: Option<String>,
    /// The observed evidence this classification came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
    /// Why the classification is not stronger than it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl OperationDeclaration {
    pub fn unknown(name: &str, reason: impl Into<String>) -> Self {
        Self {
            name: name.to_string(),
            availability: OperationAvailability::Unknown,
            scope: OperationScope::Request,
            guarantee: Guarantee::Advisory,
            native_namespace: None,
            evidence: None,
            reason: Some(reason.into()),
        }
    }
}

/// One measured or declared capacity of a backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacityEntry {
    pub pool: CapacityPool,
    pub unit: CapacityUnit,
    /// `None` means the capacity was not observed. It is never replaced by a
    /// fabricated number, and never by zero.
    #[serde(default)]
    pub value: Option<u64>,
    pub provenance: CapacityProvenance,
}

/// The capability snapshot of one bound backend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackendCapabilitySnapshot {
    pub capability_id: String,
    /// Digest of the provider implementation that produced this snapshot.
    pub provider_implementation_digest: String,
    pub backend_family: BackendFamily,
    #[serde(default)]
    pub backend_build: Option<String>,
    pub transport: TransportKind,
    #[serde(default)]
    pub configuration_digest: Option<String>,
    #[serde(default)]
    pub engine_incarnation: Option<String>,
    #[serde(default)]
    pub model_fingerprint: Option<String>,
    #[serde(default)]
    pub tokenizer_fingerprint: Option<String>,
    #[serde(default)]
    pub template_fingerprint: Option<String>,
    #[serde(default)]
    pub toolset_digest: Option<String>,
    pub operations: Vec<OperationDeclaration>,
    pub capacities: Vec<CapacityEntry>,
    /// Raw probe responses, kept verbatim as the evidence behind the
    /// classifications above.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_evidence: Vec<serde_json::Value>,
}

impl BackendCapabilitySnapshot {
    pub fn operation(&self, name: &str) -> Option<&OperationDeclaration> {
        self.operations.iter().find(|operation| operation.name == name)
    }

    /// True only for an operation this deployment actually showed as usable.
    pub fn supports(&self, name: &str) -> bool {
        matches!(
            self.operation(name).map(|operation| operation.availability),
            Some(OperationAvailability::Available)
        )
    }

    /// The classification of one operation, or an explicit unknown.
    pub fn availability(&self, name: &str) -> OperationAvailability {
        self.operation(name)
            .map(|operation| operation.availability)
            .unwrap_or(OperationAvailability::Unknown)
    }

    pub fn capacity(&self, pool: CapacityPool) -> Option<&CapacityEntry> {
        self.capacities.iter().find(|entry| entry.pool == pool)
    }

    /// The KV capacity this backend actually reported, if any. An unobserved
    /// KV pool stays unknown: it is never promoted to a guarantee.
    pub fn observed_kv_units(&self) -> Option<u64> {
        self.capacity(CapacityPool::ContextKv)
            .and_then(|entry| entry.value)
    }

    /// Whether this backend offers real retention/quota control. Only then may
    /// a lease claim a hard reservation.
    pub fn has_hard_retention(&self) -> bool {
        self.operations.iter().any(|operation| {
            matches!(operation.availability, OperationAvailability::Available)
                && matches!(operation.guarantee, Guarantee::Reserved | Guarantee::Acknowledged)
                && matches!(operation.scope, OperationScope::Engine | OperationScope::DevicePool)
        })
    }
}

/// The cache surface a routing or diagnostic read asks about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheSurface {
    /// A reusable prefix the backend keeps for later requests.
    PrefixCache,
    /// A caller-supplied prompt cache hint key.
    PromptCacheKey,
    /// A request-level cache isolation salt.
    CacheSalt,
    /// KV transfer/connector parameters carried by the request.
    KvTransferParams,
    /// Native KV hint actions on the request envelope.
    KvHints,
    /// Provider-reported cache read/write counters.
    CacheReadAccounting,
}

/// The quota observation surface a routing or diagnostic read asks about.
///
/// The names mirror the quota observer's source kinds, so one provider
/// declaration and one recorded quota snapshot describe the same surface
/// instead of two vocabularies. A binding that declares no support for a
/// surface is not read through it, and one that never declared it stays
/// unknown rather than being approximated by another surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuotaSurface {
    ApiHeaders,
    AdminApi,
    CliStatusline,
    CliUi,
    Manual,
    LocalMeter,
}

/// How far up the evidence ladder one declared fact got.
///
/// None of these rungs proves that one request took effect: an installed
/// implementation claiming a surface is not a deployment enabling it, and a
/// deployment declaring it is not a terminal receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeclarationSource {
    /// Neither the implementation nor this deployment's probe declared it.
    Undeclared,
    /// The installed provider implementation declares it.
    ProviderImplementation,
    /// This deployment's own probe response declared it.
    Probe,
}

/// One declared fact: the support state together with the rung it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeclaredCapability {
    pub support: OperationAvailability,
    pub source: DeclarationSource,
}

impl DeclaredCapability {
    /// The absence of a declaration. It is never a claim in either direction.
    pub const UNDECLARED: Self = Self {
        support: OperationAvailability::Unknown,
        source: DeclarationSource::Undeclared,
    };

    /// This implementation declares the fact available.
    pub const fn implemented() -> Self {
        Self {
            support: OperationAvailability::Available,
            source: DeclarationSource::ProviderImplementation,
        }
    }

    /// This implementation declares that it will not attempt the action.
    pub const fn refused() -> Self {
        Self {
            support: OperationAvailability::Unsupported,
            source: DeclarationSource::ProviderImplementation,
        }
    }

    pub fn is_undeclared(self) -> bool {
        self.source == DeclarationSource::Undeclared
    }

    /// Only an actual `available` declaration permits an action that needs the
    /// fact.
    pub fn is_available(self) -> bool {
        matches!(self.support, OperationAvailability::Available)
    }

    /// The declaration says the action will not work as bound: unsupported, or
    /// available only after configuration this binding does not have.
    pub fn is_refusal(self) -> bool {
        matches!(
            self.support,
            OperationAvailability::Unsupported | OperationAvailability::RequiresConfiguration
        )
    }
}

/// The cache surfaces of one provider binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CacheSurfaces {
    pub prefix_cache: DeclaredCapability,
    pub prompt_cache_key: DeclaredCapability,
    pub cache_salt: DeclaredCapability,
    pub kv_transfer_params: DeclaredCapability,
    pub kv_hints: DeclaredCapability,
    pub cache_read_accounting: DeclaredCapability,
}

impl CacheSurfaces {
    /// No cache surface was declared by anyone.
    pub const UNDECLARED: Self = Self {
        prefix_cache: DeclaredCapability::UNDECLARED,
        prompt_cache_key: DeclaredCapability::UNDECLARED,
        cache_salt: DeclaredCapability::UNDECLARED,
        kv_transfer_params: DeclaredCapability::UNDECLARED,
        kv_hints: DeclaredCapability::UNDECLARED,
        cache_read_accounting: DeclaredCapability::UNDECLARED,
    };

    pub fn support(self, surface: CacheSurface) -> DeclaredCapability {
        match surface {
            CacheSurface::PrefixCache => self.prefix_cache,
            CacheSurface::PromptCacheKey => self.prompt_cache_key,
            CacheSurface::CacheSalt => self.cache_salt,
            CacheSurface::KvTransferParams => self.kv_transfer_params,
            CacheSurface::KvHints => self.kv_hints,
            CacheSurface::CacheReadAccounting => self.cache_read_accounting,
        }
    }
}

/// The quota observation surfaces of one provider binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuotaSurfaces {
    pub api_headers: DeclaredCapability,
    pub admin_api: DeclaredCapability,
    pub cli_statusline: DeclaredCapability,
    pub cli_ui: DeclaredCapability,
    pub manual: DeclaredCapability,
    pub local_meter: DeclaredCapability,
}

impl QuotaSurfaces {
    /// No quota surface was declared by anyone.
    pub const UNDECLARED: Self = Self {
        api_headers: DeclaredCapability::UNDECLARED,
        admin_api: DeclaredCapability::UNDECLARED,
        cli_statusline: DeclaredCapability::UNDECLARED,
        cli_ui: DeclaredCapability::UNDECLARED,
        manual: DeclaredCapability::UNDECLARED,
        local_meter: DeclaredCapability::UNDECLARED,
    };

    pub fn support(self, surface: QuotaSurface) -> DeclaredCapability {
        match surface {
            QuotaSurface::ApiHeaders => self.api_headers,
            QuotaSurface::AdminApi => self.admin_api,
            QuotaSurface::CliStatusline => self.cli_statusline,
            QuotaSurface::CliUi => self.cli_ui,
            QuotaSurface::Manual => self.manual,
            QuotaSurface::LocalMeter => self.local_meter,
        }
    }
}

/// What one provider binding declared about the facts routing and diagnostics
/// need.
///
/// The model name and the backend family are not declarations: a binding that
/// never declared streaming, a cache surface or a quota surface stays
/// `Unknown` per fact, and no consumer may read that as support. Only the
/// installed implementation and this deployment's probe can declare a fact;
/// a real terminal remains the only proof that it took effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCapabilityDeclaration {
    pub streaming: DeclaredCapability,
    pub cache: CacheSurfaces,
    pub quota: QuotaSurfaces,
}

impl ProviderCapabilityDeclaration {
    /// No installed implementation and no probe declared anything.
    pub const UNDECLARED: Self = Self {
        streaming: DeclaredCapability::UNDECLARED,
        cache: CacheSurfaces::UNDECLARED,
        quota: QuotaSurfaces::UNDECLARED,
    };

    /// The declaration of an implementation that will not attempt anything:
    /// every action it could be asked for is refused outright.
    pub const fn refused() -> Self {
        Self {
            streaming: DeclaredCapability::refused(),
            cache: CacheSurfaces {
                prefix_cache: DeclaredCapability::refused(),
                prompt_cache_key: DeclaredCapability::refused(),
                cache_salt: DeclaredCapability::refused(),
                kv_transfer_params: DeclaredCapability::refused(),
                kv_hints: DeclaredCapability::refused(),
                cache_read_accounting: DeclaredCapability::refused(),
            },
            quota: QuotaSurfaces {
                api_headers: DeclaredCapability::refused(),
                admin_api: DeclaredCapability::refused(),
                cli_statusline: DeclaredCapability::refused(),
                cli_ui: DeclaredCapability::refused(),
                manual: DeclaredCapability::refused(),
                local_meter: DeclaredCapability::refused(),
            },
        }
    }

    /// `true` when no fact of this binding was declared at all.
    pub fn is_undeclared(&self) -> bool {
        self.streaming.is_undeclared()
            && [
                self.cache.prefix_cache,
                self.cache.prompt_cache_key,
                self.cache.cache_salt,
                self.cache.kv_transfer_params,
                self.cache.kv_hints,
                self.cache.cache_read_accounting,
                self.quota.api_headers,
                self.quota.admin_api,
                self.quota.cli_statusline,
                self.quota.cli_ui,
                self.quota.manual,
                self.quota.local_meter,
            ]
            .iter()
            .all(|fact| fact.is_undeclared())
    }

    /// The fact one routing requirement asks about.
    pub fn fact(&self, requirement: CapabilityRequirement) -> DeclaredCapability {
        match requirement {
            CapabilityRequirement::Streaming => self.streaming,
            CapabilityRequirement::Cache(surface) => self.cache.support(surface),
            CapabilityRequirement::Quota(surface) => self.quota.support(surface),
        }
    }

    /// Classify the declaration from what this deployment's probe actually
    /// declared.
    ///
    /// Cache surfaces map to the native operations that back them, and
    /// streaming to a deployment declaration of its entry point. A snapshot
    /// that never named a surface leaves it undeclared; naming a native
    /// namespace or a backend family never grants one.
    pub fn from_snapshot(snapshot: &BackendCapabilitySnapshot) -> Self {
        Self {
            streaming: probe_fact(snapshot, &[OP_STREAMING]),
            cache: CacheSurfaces {
                prefix_cache: probe_fact(
                    snapshot,
                    &[NATIVE_VLLM_PREFIX_CACHING, NATIVE_NINFER_PREFIX_REUSE],
                ),
                prompt_cache_key: probe_fact(snapshot, &[NATIVE_NINFER_PROMPT_CACHE_KEY]),
                cache_salt: probe_fact(snapshot, &[NATIVE_VLLM_CACHE_SALT]),
                kv_transfer_params: probe_fact(snapshot, &[NATIVE_VLLM_KV_TRANSFER_PARAMS]),
                kv_hints: probe_fact(snapshot, &[NATIVE_VLLM_KV_HINTS]),
                cache_read_accounting: probe_fact(snapshot, &[NATIVE_ONE_CAT_CACHE_READ_USAGE]),
            },
            // No current backend declares a quota observation surface in its
            // probe response, and a model list never shows one. The quota
            // surfaces therefore stay undeclared here; only their own
            // configuration can declare them.
            quota: QuotaSurfaces::UNDECLARED,
        }
    }

    /// Apply a probe's declaration over the installed implementation's claims.
    ///
    /// A probe fact is the stronger rung and replaces an implementation claim.
    /// A disagreement between the two rungs is `Unknown` instead of a winner
    /// chosen by order, and a probe that stayed silent about a fact does not
    /// erase what the implementation declared.
    pub fn with_observation(declared: &Self, observed: &Self) -> Self {
        Self {
            streaming: strongest(declared.streaming, observed.streaming),
            cache: CacheSurfaces {
                prefix_cache: strongest(declared.cache.prefix_cache, observed.cache.prefix_cache),
                prompt_cache_key: strongest(
                    declared.cache.prompt_cache_key,
                    observed.cache.prompt_cache_key,
                ),
                cache_salt: strongest(declared.cache.cache_salt, observed.cache.cache_salt),
                kv_transfer_params: strongest(
                    declared.cache.kv_transfer_params,
                    observed.cache.kv_transfer_params,
                ),
                kv_hints: strongest(declared.cache.kv_hints, observed.cache.kv_hints),
                cache_read_accounting: strongest(
                    declared.cache.cache_read_accounting,
                    observed.cache.cache_read_accounting,
                ),
            },
            quota: QuotaSurfaces {
                api_headers: strongest(declared.quota.api_headers, observed.quota.api_headers),
                admin_api: strongest(declared.quota.admin_api, observed.quota.admin_api),
                cli_statusline: strongest(
                    declared.quota.cli_statusline,
                    observed.quota.cli_statusline,
                ),
                cli_ui: strongest(declared.quota.cli_ui, observed.quota.cli_ui),
                manual: strongest(declared.quota.manual, observed.quota.manual),
                local_meter: strongest(declared.quota.local_meter, observed.quota.local_meter),
            },
        }
    }

    /// The routing read of one requirement. Only an actual declaration permits
    /// the action; an undeclared fact stays unknown and is never promoted.
    pub fn verdict(&self, requirement: CapabilityRequirement) -> CapabilityVerdict {
        let fact = self.fact(requirement);
        match fact.support {
            OperationAvailability::Available => CapabilityVerdict::Declared,
            OperationAvailability::Unsupported => CapabilityVerdict::Refused {
                code: CAPABILITY_UNSUPPORTED_CODE,
                reason: format!(
                    "{} is declared unsupported by this provider binding",
                    requirement.as_str()
                ),
            },
            OperationAvailability::RequiresConfiguration => CapabilityVerdict::Refused {
                code: CAPABILITY_REQUIRES_CONFIGURATION_CODE,
                reason: format!(
                    "{} requires configuration this provider binding does not have",
                    requirement.as_str()
                ),
            },
            OperationAvailability::Unknown => CapabilityVerdict::Undeclared {
                reason: format!(
                    "{} was not declared by the provider implementation or this deployment's probe",
                    requirement.as_str()
                ),
            },
        }
    }
}

/// One fact routing asks a provider binding to have declared.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapabilityRequirement {
    Streaming,
    Cache(CacheSurface),
    Quota(QuotaSurface),
}

impl CapabilityRequirement {
    /// The stable name used in routing errors and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Streaming => "streaming",
            Self::Cache(CacheSurface::PrefixCache) => "cache.prefix_cache",
            Self::Cache(CacheSurface::PromptCacheKey) => "cache.prompt_cache_key",
            Self::Cache(CacheSurface::CacheSalt) => "cache.cache_salt",
            Self::Cache(CacheSurface::KvTransferParams) => "cache.kv_transfer_params",
            Self::Cache(CacheSurface::KvHints) => "cache.kv_hints",
            Self::Cache(CacheSurface::CacheReadAccounting) => "cache.cache_read_accounting",
            Self::Quota(QuotaSurface::ApiHeaders) => "quota.api_headers",
            Self::Quota(QuotaSurface::AdminApi) => "quota.admin_api",
            Self::Quota(QuotaSurface::CliStatusline) => "quota.cli_statusline",
            Self::Quota(QuotaSurface::CliUi) => "quota.cli_ui",
            Self::Quota(QuotaSurface::Manual) => "quota.manual",
            Self::Quota(QuotaSurface::LocalMeter) => "quota.local_meter",
        }
    }
}

/// The routing verdict of one declared requirement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityVerdict {
    /// The binding declared the fact available.
    Declared,
    /// The declaration refuses the action; dispatch must not proceed.
    Refused { code: &'static str, reason: String },
    /// Nothing declared the fact. The action may still be attempted, but the
    /// fact is never recorded as supported by that attempt.
    Undeclared { reason: String },
}

impl CapabilityVerdict {
    /// Whether the declaration forbids the action.
    ///
    /// An undeclared fact does not forbid it: refusing would assert an
    /// unproved "unsupported" instead, and only a real declaration may claim
    /// that.
    pub fn refuses_dispatch(&self) -> bool {
        matches!(self, Self::Refused { .. })
    }

    /// The reason of a refusal or of the absence of a declaration.
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Declared => None,
            Self::Refused { reason, .. } | Self::Undeclared { reason } => Some(reason),
        }
    }
}

/// Read one declared fact from the probe's own operations. Only operations the
/// probe actually classified count; several contradictory ones are `Unknown`.
fn probe_fact(snapshot: &BackendCapabilitySnapshot, names: &[&str]) -> DeclaredCapability {
    let mut declared: Option<OperationAvailability> = None;
    for name in names {
        let Some(operation) = snapshot.operation(name) else {
            continue;
        };
        declared = Some(match declared {
            None => operation.availability,
            Some(previous) => merge_operation_availability(previous, operation.availability),
        });
    }
    match declared {
        None => DeclaredCapability::UNDECLARED,
        Some(support) => DeclaredCapability {
            support,
            source: DeclarationSource::Probe,
        },
    }
}

/// The stronger of two rungs for one fact. Silence from the probe keeps the
/// implementation's claim; an actual disagreement has no winner.
fn strongest(declared: DeclaredCapability, observed: DeclaredCapability) -> DeclaredCapability {
    if observed.is_undeclared() {
        return declared;
    }
    if declared.is_undeclared() || declared.support == observed.support {
        return observed;
    }
    DeclaredCapability {
        support: OperationAvailability::Unknown,
        source: DeclarationSource::Probe,
    }
}

/// Candidate operations per backend family. They are candidates, not claims:
/// each one is classified from the probe evidence, and stays `Unknown` when the
/// deployment never demonstrated it.
pub fn candidate_operations(family: &BackendFamily) -> Vec<(&'static str, &'static str)> {
    let mut operations = match family {
        BackendFamily::NInfer => vec![
            (NATIVE_NINFER_PREFIX_REUSE, NATIVE_NINFER_NAMESPACE),
            (NATIVE_NINFER_RESPONSES_CONTINUATION, NATIVE_NINFER_NAMESPACE),
            (NATIVE_NINFER_PROMPT_CACHE_KEY, NATIVE_NINFER_NAMESPACE),
            (NATIVE_NINFER_DEVICE_STATE_SLOTS, NATIVE_NINFER_NAMESPACE),
        ],
        BackendFamily::Strata => vec![
            (NATIVE_STRATA_CONVERSATION_PARKING, NATIVE_STRATA_NAMESPACE),
            (NATIVE_STRATA_PARALLEL_DECODE, NATIVE_STRATA_NAMESPACE),
            (NATIVE_STRATA_NATIVE_EVENTS, NATIVE_STRATA_NAMESPACE),
            (NATIVE_STRATA_SLOT_SAVE_RESTORE, NATIVE_STRATA_NAMESPACE),
        ],
        BackendFamily::Vllm => vec![
            (NATIVE_VLLM_PREFIX_CACHING, NATIVE_VLLM_NAMESPACE),
            (NATIVE_VLLM_CACHE_SALT, NATIVE_VLLM_NAMESPACE),
            (NATIVE_VLLM_PRIORITY, NATIVE_VLLM_NAMESPACE),
            (NATIVE_VLLM_KV_TRANSFER_PARAMS, NATIVE_VLLM_NAMESPACE),
            (NATIVE_VLLM_KV_HINTS, NATIVE_VLLM_NAMESPACE),
        ],
        BackendFamily::OneCat => vec![
            (NATIVE_ONE_CAT_SM70_DIAGNOSTICS, NATIVE_ONE_CAT_NAMESPACE),
            (NATIVE_ONE_CAT_CACHE_READ_USAGE, NATIVE_ONE_CAT_NAMESPACE),
            (NATIVE_ONE_CAT_RESET_PREFIX_CACHE, NATIVE_ONE_CAT_NAMESPACE),
        ],
        BackendFamily::Anthropic => vec![
            (OP_TOKEN_COUNT, ""),
            (OP_MESSAGE_BATCH, ""),
        ],
        BackendFamily::OpenAiCompatible | BackendFamily::Other(_) => vec![(OP_TOKEN_COUNT, "")],
    };
    // Every transport can be asked to stream, so the fact is a candidate for
    // every binding. Only a deployment whose probe declares the entry point
    // makes it available; the transport name itself declares nothing.
    operations.push((OP_STREAMING, ""));
    operations
}

pub const OP_TOKEN_COUNT: &str = "messages.count_tokens";
pub const OP_MESSAGE_BATCH: &str = "messages.batch";
pub const OP_MODEL_METADATA: &str = "model.metadata";
/// The streaming entry point of one binding. A deployment that declares it can
/// make the fact available; it is never assumed from the transport or family.
pub const OP_STREAMING: &str = "inference.streaming";

/// The routing error code of a binding that declared a requirement unsupported.
pub const CAPABILITY_UNSUPPORTED_CODE: &str = "PROVIDER_CAPABILITY_UNSUPPORTED";
/// The routing error code of a requirement the binding declared it needs
/// configuration for.
pub const CAPABILITY_REQUIRES_CONFIGURATION_CODE: &str =
    "PROVIDER_CAPABILITY_REQUIRES_CONFIGURATION";

pub const NATIVE_NINFER_NAMESPACE: &str = "native.ninfer";
pub const NATIVE_NINFER_PREFIX_REUSE: &str = "ninfer.prefix_reuse";
pub const NATIVE_NINFER_RESPONSES_CONTINUATION: &str = "ninfer.responses_continuation";
pub const NATIVE_NINFER_PROMPT_CACHE_KEY: &str = "ninfer.prompt_cache_key";
pub const NATIVE_NINFER_DEVICE_STATE_SLOTS: &str = "ninfer.device_state_slots";

pub const NATIVE_STRATA_NAMESPACE: &str = "native.strata";
pub const NATIVE_STRATA_CONVERSATION_PARKING: &str = "strata.conversation_parking";
pub const NATIVE_STRATA_PARALLEL_DECODE: &str = "strata.parallel_decode";
pub const NATIVE_STRATA_NATIVE_EVENTS: &str = "strata.native_events";
pub const NATIVE_STRATA_SLOT_SAVE_RESTORE: &str = "strata.slot_save_restore";

pub const NATIVE_VLLM_NAMESPACE: &str = "native.vllm";
pub const NATIVE_VLLM_PREFIX_CACHING: &str = "vllm.prefix_caching";
pub const NATIVE_VLLM_CACHE_SALT: &str = "vllm.cache_salt";
pub const NATIVE_VLLM_PRIORITY: &str = "vllm.priority";
pub const NATIVE_VLLM_KV_TRANSFER_PARAMS: &str = "vllm.kv_transfer_params";
pub const NATIVE_VLLM_KV_HINTS: &str = "vllm.kv_hints";

pub const NATIVE_ONE_CAT_NAMESPACE: &str = "native.1cat";
pub const NATIVE_ONE_CAT_SM70_DIAGNOSTICS: &str = "1cat.sm70_diagnostics";
pub const NATIVE_ONE_CAT_CACHE_READ_USAGE: &str = "1cat.cache_read_usage";
pub const NATIVE_ONE_CAT_RESET_PREFIX_CACHE: &str = "1cat.reset_prefix_cache";

/// Classify the candidate operations of one binding from what the probe
/// actually returned.
///
/// An operation counts as available only when the backend itself named it in
/// the probe evidence. Naming a native namespace in a profile is not evidence:
/// an OpenAI-compatible endpoint that happens to be labelled `native.vllm`
/// grants no vLLM guarantee. No classification here can produce a reservation:
/// a probe shows that a deployment exposed an operation, never that a request
/// reserved a resource, so the guarantee stays best effort.
pub fn classify_operations(
    family: &BackendFamily,
    evidence: &[serde_json::Value],
) -> Vec<OperationDeclaration> {
    // The declared profile family is not the only source of candidates: a
    // backend that speaks an OpenAI-compatible surface can still be a vLLM
    // engine underneath, and its own metrics prove which family it is. Only
    // verbatim evidence adds candidates — the profile name never does.
    let mut families = vec![family.clone()];
    for document in evidence {
        for line in probe_body_lines(document) {
            let Some((metric, _)) = metric_line(line.trim()) else {
                continue;
            };
            let evidenced = if metric.starts_with("vllm:") {
                BackendFamily::Vllm
            } else {
                continue;
            };
            if !families.contains(&evidenced) {
                families.push(evidenced);
            }
        }
    }
    let mut operations = Vec::new();
    for (name, namespace) in families
        .iter()
        .flat_map(|family| candidate_operations(family))
    {
        // A name in an affirmative list, a true flag or an explicit available
        // declaration can show deployment support. A map key can also describe
        // an unavailable operation, so its value must survive classification.
        let labelled = evidence.iter().find_map(|document| {
            document_enables_operation(document, name)
        });
        let declared = evidence
            .iter()
            .filter_map(|document| document_operation_availability(document, name))
            .chain(labelled.as_ref().map(|_| OperationAvailability::Available))
            .reduce(merge_operation_availability);
        // A figure read from the engine's own configuration is an engine-level
        // fact (the deployment enabled it), not a per-request control. The
        // guarantee stays best effort either way: an enabled cache is not a
        // reservation, and no probe shows one request took effect.
        // A probe that never mentioned this operation has not classified it:
        // silence is neither a refusal nor a claim, so no declaration is
        // emitted for it and every reader keeps it undeclared.
        let Some(support) = declared else {
            continue;
        };
        let operation = if support == OperationAvailability::Available {
            OperationDeclaration {
                name: name.to_string(),
                availability: OperationAvailability::Available,
                scope: if labelled.is_some() {
                    OperationScope::Engine
                } else {
                    OperationScope::Request
                },
                guarantee: Guarantee::BestEffort,
                native_namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
                evidence: Some(
                    labelled.unwrap_or_else(|| {
                        "backend named this operation in its probe response".into()
                    }),
                ),
                reason: None,
            }
        } else {
            OperationDeclaration {
                name: name.to_string(),
                availability: support,
                scope: OperationScope::Request,
                guarantee: Guarantee::Advisory,
                native_namespace: (!namespace.is_empty()).then(|| namespace.to_string()),
                evidence: None,
                reason: Some(match support {
                    OperationAvailability::RequiresConfiguration => {
                        "the backend declared that this operation requires configuration"
                    }
                    OperationAvailability::Unsupported => {
                        "the backend declared that this operation is unsupported"
                    }
                    _ => {
                        "the probe declaration is unknown, nonaffirmative or conflicting; \
                         the raw evidence is retained and no operation support is claimed"
                    }
                }.into()),
            }
        };
        operations.push(operation);
    }
    operations
}

/// Read affirmative names and operation-keyed declarations without promoting a
/// negative value into availability. A structured declaration uses the same
/// availability vocabulary as the capability snapshot; other shapes stay
/// unknown. Scope and reservation guarantees are never inferred from a name.
fn document_operation_availability(
    document: &serde_json::Value,
    name: &str,
) -> Option<OperationAvailability> {
    match document {
        serde_json::Value::Object(map) => {
            let declared = map.get(name).map(|value| match value {
                serde_json::Value::Bool(true) => OperationAvailability::Available,
                serde_json::Value::Object(fields) => {
                    match fields.get("availability").and_then(serde_json::Value::as_str) {
                        Some("available") => OperationAvailability::Available,
                        Some("requires_configuration") => OperationAvailability::RequiresConfiguration,
                        Some("unsupported") => OperationAvailability::Unsupported,
                        _ => OperationAvailability::Unknown,
                    }
                }
                _ => OperationAvailability::Unknown,
            });
            map.iter()
                .filter(|(key, _)| key.as_str() != name)
                .filter_map(|(_, value)| document_operation_availability(value, name))
                .chain(declared)
                .reduce(merge_operation_availability)
        }
        serde_json::Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                serde_json::Value::String(text) if text == name => {
                    Some(OperationAvailability::Available)
                }
                other => document_operation_availability(other, name),
            })
            .reduce(merge_operation_availability),
        _ => None,
    }
}

/// Conflicting probe declarations have no authoritative winner. Unknown is
/// sticky within one snapshot, independent of document or object-key order.
fn merge_operation_availability(
    left: OperationAvailability,
    right: OperationAvailability,
) -> OperationAvailability {
    if left == right {
        left
    } else {
        OperationAvailability::Unknown
    }
}

/// The verbatim samples one non-JSON probe body retained. The probe keeps them
/// exactly as the endpoint sent them, because they are the evidence a derived
/// figure or classification is read from.
fn probe_body_lines(document: &serde_json::Value) -> Vec<&str> {
    document
        .get(PROBE_BODY_KEY)
        .and_then(|body| body.get("retained_lines"))
        .and_then(|lines| lines.as_array())
        .map(|lines| lines.iter().filter_map(|line| line.as_str()).collect())
        .unwrap_or_default()
}

/// Whether a probe document shows one operation enabled through a literal
/// backend field, with the exact line it was read from.
///
/// This is the deployment-enabled rung of the evidence ladder, not proof that a
/// request took effect. Only documented fields of the metric's own family are
/// read; anything else leaves the operation `Unknown`.
fn document_enables_operation(document: &serde_json::Value, name: &str) -> Option<String> {
    for line in probe_body_lines(document) {
        let line = line.trim();
        let Some((metric, labels)) = metric_line(line) else { continue };
        let label = |key: &str| {
            labels
                .iter()
                .find(|(label, _)| *label == key)
                .map(|(_, value)| *value)
        };
        let enabled = match (metric, name) {
            // The engine's effective cache configuration, not a request field.
            (KV_CACHE_CONFIG_METRIC, NATIVE_VLLM_PREFIX_CACHING) => {
                label("enable_prefix_caching").is_some_and(|value| value.eq_ignore_ascii_case("true"))
            }
            _ => false,
        };
        if enabled {
            return Some(format!("{line} => the engine reports this operation enabled"));
        }
    }
    None
}

/// A non-JSON probe body, kept with the endpoint it came from so that a figure
/// derived from it stays auditable.
pub const PROBE_BODY_KEY: &str = "probe_body";

/// The vLLM-family cache configuration metric. Its labels carry the engine's KV
/// block geometry; the sample value itself is not used.
pub const KV_CACHE_CONFIG_METRIC: &str = "vllm:cache_config_info";
/// The 1Cat-vLLM total KV block count metric. Combined with an explicit
/// `SHENKO_BROKER_KV_BLOCK_SIZE` deployment setting only when the engine does
/// not directly report `vllm:cache_config_info` or `/v1/1cat/status`.
pub const ONECAT_KV_BLOCKS_TOTAL_METRIC: &str = "onecat_kv_cache_blocks_total";

/// The metrics lines one snapshot retains. A Prometheus surface is unbounded,
/// so only the samples that can establish a residency pool figure are kept —
/// verbatim, because they are the evidence the figure came from.
pub const KV_METRICS: &[&str] = &[KV_CACHE_CONFIG_METRIC, ONECAT_KV_BLOCKS_TOTAL_METRIC];
const RUNNING_REQUESTS: &str = "vllm:num_requests_running";
const WAITING_REQUESTS: &str = "vllm:num_requests_waiting";
const ONECAT_RUNNING_REQUESTS: &str = "onecat_requests_running";
const ONECAT_WAITING_REQUESTS: &str = "onecat_requests_waiting";

#[derive(Clone, Copy)]
struct RequestMetricFamily {
    running: &'static str,
    waiting: &'static str,
    model_label: &'static str,
}

const VLLM_REQUEST_METRICS: RequestMetricFamily = RequestMetricFamily {
    running: RUNNING_REQUESTS,
    waiting: WAITING_REQUESTS,
    model_label: "model_name",
};

const ONECAT_REQUEST_METRICS: RequestMetricFamily = RequestMetricFamily {
    running: ONECAT_RUNNING_REQUESTS,
    waiting: ONECAT_WAITING_REQUESTS,
    model_label: "model",
};

fn is_kv_metric_line(line: &str) -> bool {
    matches!(
        metric_line_name(line),
        Some(KV_CACHE_CONFIG_METRIC | ONECAT_KV_BLOCKS_TOTAL_METRIC)
    )
}

fn select_request_metric_family(document: &serde_json::Value) -> Option<RequestMetricFamily> {
    let mut has_onecat = false;
    for line in probe_body_lines(document) {
        let line = line.trim();
        if is_kv_metric_line(line) {
            continue;
        }
        let (name, _, _) = metric_sample(line)?;
        if matches!(name, RUNNING_REQUESTS | WAITING_REQUESTS) {
            return Some(VLLM_REQUEST_METRICS);
        }
        if matches!(name, ONECAT_RUNNING_REQUESTS | ONECAT_WAITING_REQUESTS) {
            has_onecat = true;
        }
    }
    has_onecat.then_some(ONECAT_REQUEST_METRICS)
}

/// What an engine reports about its own running and waiting requests.
/// A request whose outcome is unknown can only still run as one of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineLoad {
    /// Requests that can include one of the asked model.
    pub in_flight: u64,
    /// Requests of every model on the engine.
    pub engine_in_flight: u64,
    /// The verbatim lines the figures come from.
    pub samples: Vec<String>,
}

fn parse_request_count(tail: &str) -> Option<u64> {
    let mut fields = tail.split_whitespace();
    let sample = fields.next()?.parse::<f64>().ok()?;
    if let Some(timestamp) = fields.next() {
        timestamp.parse::<i64>().ok()?;
    }
    if fields.next().is_some() {
        return None;
    }
    (sample >= 0.0 && sample.fract() == 0.0 && sample <= f64::from(u32::MAX)).then_some(sample as u64)
}

/// 只接受同一次采样里成对的 running/waiting 计数。带 `model_name`（或 1Cat 的 `model`）
/// 标签的计量只描述它自己那个模型，没有该标签的计量计的是整个 engine
/// 副本——那是引擎自报的在途计算。缺项、重复项、无效值或只有别的模型的数据时没有结论。
fn model_load(document: &serde_json::Value, model: &str) -> Option<EngineLoad> {
    let family = select_request_metric_family(document)?;
    let mut engines = std::collections::BTreeMap::new();
    let mut load = EngineLoad { in_flight: 0, engine_in_flight: 0, samples: Vec::new() };
    for line in probe_body_lines(document) {
        let line = line.trim();
        if is_kv_metric_line(line) {
            continue;
        }
        let (name, labels, tail) = metric_sample(line)?;
        let bit = if name == family.running {
            1u8
        } else if name == family.waiting {
            2u8
        } else {
            continue;
        };
        let count = parse_request_count(tail)?;
        load.engine_in_flight += count;
        let label = |key: &str| labels.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        if let Some(labeled) = label(family.model_label) && labeled != model { continue; }
        let seen = engines.entry(label("engine").unwrap_or("")).or_insert(0u8);
        if *seen & bit != 0 { return None; }
        *seen |= bit;
        load.in_flight += count;
        load.samples.push(line.to_owned());
    }
    (!engines.is_empty() && engines.values().all(|bits| *bits == 3)).then_some(load)
}

/// 当物理引擎已切换到其他模型、原模型不再出现在 `/metrics` 的模型标签中时，
/// 要求本次 `/metrics` 至少包含一对有效的 running/waiting 样本，且**全部**在服
/// `(model, engine)` 对均严格成对、无重复项。原模型可能只是换了名字，所以整个引擎的
/// 在途与排队请求都算作可能属于它。
/// 若原模型仍出现在 `/metrics` 中，则不适用跨模型分支（返回 `None`）。
/// 本函数只是双重证据的第一步，调用方仍须读取 `/v1/models` 证实原模型已卸载。
fn engine_wide_load(document: &serde_json::Value, original_model: &str) -> Option<EngineLoad> {
    let family = select_request_metric_family(document)?;
    let mut pairs = std::collections::BTreeMap::new();
    let mut load = EngineLoad { in_flight: 0, engine_in_flight: 0, samples: Vec::new() };
    for line in probe_body_lines(document) {
        let line = line.trim();
        if is_kv_metric_line(line) {
            continue;
        }
        let (name, labels, tail) = metric_sample(line)?;
        let bit = if name == family.running {
            1u8
        } else if name == family.waiting {
            2u8
        } else {
            continue;
        };
        let count = parse_request_count(tail)?;
        let label = |key: &str| labels.iter().find(|(k, _)| *k == key).map(|(_, v)| *v);
        let labeled_model = label(family.model_label);
        if labeled_model == Some(original_model) {
            return None;
        }
        let seen = pairs
            .entry((labeled_model, label("engine").unwrap_or("")))
            .or_insert(0u8);
        if *seen & bit != 0 {
            return None;
        }
        *seen |= bit;
        load.in_flight += count;
        load.engine_in_flight += count;
        load.samples.push(line.to_owned());
    }
    (!pairs.is_empty() && pairs.values().all(|bits| *bits == 3)).then_some(load)
}

/// 校验 `/v1/models` 返回的非空完整模型列表，证实 `original_model` 当前未加载。
/// 列表为空、截断（`has_more: true`）、结构非法或仍包含原模型时均 fail-closed 返回 `None`。
fn model_absent_from_models_list(
    document: &serde_json::Value,
    original_model: &str,
) -> Option<Vec<String>> {
    if let Some(has_more) = document.get("has_more")
        && has_more != &serde_json::Value::Bool(false)
    {
        return None;
    }
    let rows = document.get("data").and_then(serde_json::Value::as_array)?;
    if rows.is_empty() {
        return None;
    }
    let mut loaded = std::collections::BTreeSet::new();
    for row in rows {
        let id = row
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.trim().is_empty())?;
        if id == original_model {
            return None;
        }
        loaded.insert(id.to_owned());
    }
    (!loaded.is_empty()).then(|| loaded.into_iter().collect())
}

fn format_unloaded_model_evidence(
    models_path: &str,
    original_model: &str,
    loaded_models: &[String],
) -> String {
    const MAX_DISPLAY: usize = 16;
    let listed = if loaded_models.len() <= MAX_DISPLAY {
        loaded_models.join(", ")
    } else {
        format!(
            "{}, ... (+{} more)",
            loaded_models[..MAX_DISPLAY].join(", "),
            loaded_models.len() - MAX_DISPLAY
        )
    };
    format!("{models_path}: model={original_model:?} not loaded; active_models=[{listed}]")
}

fn normalize_idle_models_document(
    protocol: crate::ApiProtocol,
    value: serde_json::Value,
) -> Option<serde_json::Value> {
    if protocol == crate::ApiProtocol::GoogleGenerativeAi {
        if let Some(token) = value.get("nextPageToken")
            && token.as_str() != Some("")
        {
            return None;
        }
        crate::model_catalog::normalized_google_list(&value).ok()
    } else {
        Some(value)
    }
}

async fn fetch_models_document(
    client: &reqwest::Client,
    profile: &ProviderProfile,
    base_url: &str,
    api_key: Option<&str>,
) -> Option<(&'static str, serde_json::Value)> {
    let protocol = profile.api_protocol();
    let models_path = crate::model_catalog::models_path(protocol);
    let url = format!("{}{models_path}", base_url.trim_end_matches('/'));
    let mut req = crate::compat::apply_profile_auth(client.get(url), profile, api_key);
    if protocol == crate::ApiProtocol::AnthropicMessages {
        req = req.query(&[("limit", "1000")]);
    } else if protocol == crate::ApiProtocol::GoogleGenerativeAi {
        req = req.query(&[("pageSize", "1000")]);
    }
    let response = req.send().await.ok()?;
    if !response.status().is_success() {
        return None;
    }
    let value = crate::model_catalog::directory_json(response, 4 * 1024 * 1024).await.ok()?;
    let normalized = normalize_idle_models_document(protocol, value)?;
    Some((models_path, normalized))
}

/// Whether the machine answered that no program holds the engine's port. A
/// timeout or a failed name lookup says nothing about the engine.
async fn nothing_listens(client: &reqwest::Client, base_url: &str) -> bool {
    let Err(error) = client.get(base_url).send().await else { return false };
    std::iter::successors(Some(&error as &dyn std::error::Error), |error| error.source())
        .filter_map(|error| error.downcast_ref::<std::io::Error>())
        .any(|error| error.kind() == std::io::ErrorKind::ConnectionRefused)
}

pub(crate) async fn engine_load(client: &reqwest::Client, profile: &ProviderProfile,
    base_url: &str, api_key: Option<&str>, model: &str) -> Option<EngineLoad> {
    if matches!(profile.backend_family, BackendFamily::Anthropic) {
        return None;
    }
    let document = metrics_evidence(client, base_url, |builder| {
        crate::compat::apply_profile_auth(builder, profile, api_key)
    }).await;
    if let Some(load) = model_load(&document, model) {
        return Some(load);
    }
    if nothing_listens(client, base_url).await {
        return Some(EngineLoad { in_flight: 0, engine_in_flight: 0,
            samples: vec!["connection refused: the engine that held the request is gone".into()] });
    }
    let mut load = engine_wide_load(&document, model)?;
    let (models_path, models_doc) = fetch_models_document(client, profile, base_url, api_key).await?;
    let loaded_models = model_absent_from_models_list(&models_doc, model)?;
    load.samples.push(format_unloaded_model_evidence(models_path, model, &loaded_models));
    Some(load)
}

/// One residency-affecting native option of the sealed wire, and the operation
/// the backend has to have demonstrated for that option to mean anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResidencyWireOption {
    /// The sealed `native_options` key.
    pub option: &'static str,
    /// The capability operation that backs it.
    pub operation: &'static str,
}

/// The sealed native options that ask a backend to keep, isolate or move a
/// context.
///
/// Naming one is a residency request. A backend that accepted the field and
/// ignored it has not demonstrated the operation, so a lease must never become
/// a residency claim just because a payload named the option.
pub const RESIDENCY_WIRE_OPTIONS: &[ResidencyWireOption] = &[
    ResidencyWireOption {
        option: "cache_salt",
        operation: NATIVE_VLLM_CACHE_SALT,
    },
    ResidencyWireOption {
        option: "prompt_cache_key",
        operation: NATIVE_NINFER_PROMPT_CACHE_KEY,
    },
    ResidencyWireOption {
        option: "kv_transfer_params",
        operation: NATIVE_VLLM_KV_TRANSFER_PARAMS,
    },
];

/// Whether one native option is a residency request at all. Other native
/// options are passed through untouched and carry no residency meaning.
pub fn is_residency_option(option: &str) -> bool {
    RESIDENCY_WIRE_OPTIONS
        .iter()
        .any(|entry| entry.option == option)
}

/// One KV pool figure a backend reported in its own probe response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservedKvCapacity {
    /// Engine-declared KV pool size in tokens.
    pub tokens: u64,
    /// How the figure was obtained. An engine-declared pool configuration is
    /// `Configured`; it is never promoted to a measurement of live occupancy.
    pub provenance: CapacityProvenance,
    /// The exact document and labels the figure came from.
    pub evidence: String,
}

impl ObservedKvCapacity {
    /// The context-residency capacity entry for one capability snapshot.
    pub fn entry(&self) -> CapacityEntry {
        CapacityEntry {
            pool: CapacityPool::ContextKv,
            unit: CapacityUnit::Tokens,
            value: Some(self.tokens),
            provenance: self.provenance,
        }
    }
}

/// Discover the context-residency pool from what the backend reported itself.
///
/// Three boundaries decide what may be read
///
/// - A model's advertised context window (`max_model_len`, `context_length`,
///   `max_input_tokens`) is the per-request ceiling. It is never used as a
///   residency pool: one sequence window cannot keep several contexts resident.
/// - Only engine pool figures count: the vLLM-family cache configuration
///   (KV blocks x block size), SGLang's `max_total_num_tokens`, or llama.cpp's
///   `total_slots` x per-slot context.
/// - A backend that reported no recognised document leaves the pool unknown.
///   Nothing is estimated, and unknown is never turned into zero.
///
/// The built-in probes feed the Prometheus surface every adapted family
/// exposes. The JSON shapes are the same reader for an adapter that reads its
/// engine's documented status endpoint: it calls this with its own verbatim
/// evidence, so a figure always carries the document it came from. This
/// function never contacts an endpoint itself.
pub fn discover_kv_capacity(
    family: &BackendFamily,
    evidence: &[serde_json::Value],
) -> Option<ObservedKvCapacity> {
    if matches!(family, BackendFamily::Anthropic) {
        // The Messages surface reports usage, not an engine KV pool. No probe
        // response can establish residency capacity for it.
        return None;
    }
    for document in evidence {
        if let Some(figure) = prometheus_kv_figure(document) {
            return Some(figure);
        }
        if let Some(figure) = json_kv_figure(document) {
            return Some(figure);
        }
    }
    None
}

fn has_authoritative_kv_surface(evidence: &[serde_json::Value]) -> bool {
    evidence.iter().any(|document| {
        document
            .get("schema_version")
            .and_then(serde_json::Value::as_str)
            == Some("1cat-status/v1")
            || probe_body_lines(document)
                .into_iter()
                .any(|line| metric_line_name(line.trim()) == Some(KV_CACHE_CONFIG_METRIC))
    })
}

/// Discover the context-residency pool from what the backend reported itself,
/// optionally combining `onecat_kv_cache_blocks_total` with an explicit
/// deployment-configured `block_size` only when the engine did not present an
/// authoritative KV surface (`vllm:cache_config_info` or `/v1/1cat/status`).
/// A malformed authoritative KV surface fails closed instead of falling back.
/// When `bound_model` is provided, model-labelled `onecat_kv_cache_blocks_total`
/// samples must match it exactly; unlabelled engine-global samples remain valid
/// when unambiguous. Never guesses `block_size` when unset.
pub fn discover_kv_capacity_with_block_size(
    family: &BackendFamily,
    evidence: &[serde_json::Value],
    configured_block_size: Option<u64>,
    bound_model: Option<&str>,
) -> Option<ObservedKvCapacity> {
    if matches!(family, BackendFamily::Anthropic) {
        return None;
    }
    if let Some(figure) = discover_kv_capacity(family, evidence) {
        return Some(figure);
    }
    if has_authoritative_kv_surface(evidence) {
        return None;
    }
    let block_size = configured_block_size.filter(|size| *size > 0)?;
    for document in evidence {
        if let Some(figure) = onecat_blocks_kv_figure(document, block_size, bound_model) {
            return Some(figure);
        }
    }
    None
}

fn parse_positive_metric_u64(tail: &str) -> Option<u64> {
    let mut fields = tail.split_whitespace();
    let raw = fields.next()?;
    if let Some(timestamp) = fields.next() {
        timestamp.parse::<i64>().ok()?;
    }
    if fields.next().is_some() {
        return None;
    }
    if let Ok(value) = raw.parse::<u64>() {
        return (value > 0).then_some(value);
    }
    let parsed = raw.parse::<f64>().ok()?;
    if !parsed.is_finite() || parsed < 1.0 || parsed.fract() != 0.0 || parsed > ((1u64 << 53) as f64) {
        return None;
    }
    let value = parsed as u64;
    (value > 0).then_some(value)
}

fn onecat_blocks_kv_figure(
    document: &serde_json::Value,
    block_size: u64,
    bound_model: Option<&str>,
) -> Option<ObservedKvCapacity> {
    let mut observed: Option<(u64, String)> = None;
    for line in probe_body_lines(document) {
        let line = line.trim();
        if metric_line_name(line) != Some(ONECAT_KV_BLOCKS_TOTAL_METRIC) {
            continue;
        }
        let (_, labels, tail) = metric_sample(line)?;
        let model_label = labels.iter().find(|(k, _)| *k == "model").map(|(_, v)| *v);
        let model_name_label = labels
            .iter()
            .find(|(k, _)| *k == "model_name")
            .map(|(_, v)| *v);
        let labeled_model = match (model_label, model_name_label) {
            (Some(a), Some(b)) if a != b => return None,
            (Some(a), _) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(labeled) = labeled_model
            && let Some(target) = bound_model
            && labeled != target
        {
            continue;
        }
        let blocks = parse_positive_metric_u64(tail)?;
        match &observed {
            None => observed = Some((blocks, line.to_owned())),
            Some((existing, _)) if *existing == blocks => {}
            Some(_) => return None,
        }
    }
    let (blocks, line) = observed?;
    let tokens = blocks.checked_mul(block_size)?;
    (tokens > 0).then(|| ObservedKvCapacity {
        tokens,
        provenance: CapacityProvenance::Configured,
        evidence: format!(
            "{line} * SHENKO_BROKER_KV_BLOCK_SIZE={block_size} => {tokens} configured KV tokens"
        ),
    })
}

/// Read one Prometheus metrics document for a KV pool figure.
fn prometheus_kv_figure(document: &serde_json::Value) -> Option<ObservedKvCapacity> {
    for line in probe_body_lines(document) {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((name, labels)) = metric_line(line) else { continue };
        if name != KV_CACHE_CONFIG_METRIC {
            continue;
        }
        let lookup = |key: &str| {
            labels
                .iter()
                .find(|(label, _)| *label == key)
                .map(|(_, value)| *value)
        };
        let blocks = lookup("num_gpu_blocks").and_then(|value| value.parse::<u64>().ok());
        let block_size = lookup("block_size").and_then(|value| value.parse::<u64>().ok());
        let (Some(blocks), Some(block_size)) = (blocks, block_size) else { continue };
        let Some(tokens) = blocks.checked_mul(block_size) else { continue };
        if tokens == 0 {
            continue;
        }
        return Some(ObservedKvCapacity {
            tokens,
            provenance: CapacityProvenance::Configured,
            // The whole sample line is kept verbatim: the other labels matter
            // for interpretation (cache dtype, prefix caching, hybrid mamba
            // groups) and a summary would hide them. The figure is the
            // configured block geometry of the attention KV cache group, not a
            // free-headroom measurement and not a sum across cache groups.
            evidence: format!("{line} => {tokens} configured attention KV token slots"),
        });
    }
    None
}

/// Split one Prometheus sample line into its metric name and labels.
///
/// A line that does not parse is skipped: a partially understood metrics
/// document leaves the pool unknown rather than guessed.
fn unquoted_closing_brace(text: &str) -> Option<usize> {
    let mut in_quotes = false;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match character {
            '\\' if in_quotes => escaped = true,
            '"' => in_quotes = !in_quotes,
            '}' if !in_quotes => return Some(index),
            _ => {}
        }
    }
    None
}

type MetricSample<'a> = (&'a str, Vec<(&'a str, &'a str)>, &'a str);

fn metric_sample(line: &str) -> Option<MetricSample<'_>> {
    let (name, labels, tail) = match line.find('{') {
        Some(index) => {
            let name = &line[..index];
            let rest = &line[index + 1..];
            let close = unquoted_closing_brace(rest)?;
            let labels = split_labels(&rest[..close])?;
            (name, labels, rest[close + 1..].trim())
        }
        None => {
            let end = line.find(char::is_whitespace).unwrap_or(line.len());
            (&line[..end], Vec::new(), line[end..].trim())
        }
    };
    if name.is_empty() {
        return None;
    }
    Some((name, labels, tail))
}

fn metric_line(line: &str) -> Option<(&str, Vec<(&str, &str)>)> {
    metric_sample(line).map(|(name, labels, _)| (name, labels))
}

/// Split a Prometheus label set into its key/value pairs.
///
/// Values are quoted and may contain commas, so a naive split on `,` would
/// misread a real cache configuration line. A set that does not parse returns
/// `None`, which leaves the derived figure unknown rather than guessed.
fn split_labels(text: &str) -> Option<Vec<(&str, &str)>> {
    let mut labels = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let (key, tail) = rest.split_once('=')?;
        let key = key.trim();
        if key.is_empty() || labels.iter().any(|(existing, _)| *existing == key) {
            return None;
        }
        let tail = tail.trim_start();
        let mut chars = tail.char_indices();
        if chars.next().map(|(_, character)| character) != Some('"') {
            return None;
        }
        let mut escaped = false;
        let mut close = None;
        for (index, character) in chars {
            if escaped {
                escaped = false;
                continue;
            }
            match character {
                '\\' => escaped = true,
                '"' => {
                    close = Some(index);
                    break;
                }
                _ => {}
            }
        }
        let close = close?;
        labels.push((key, &tail[1..close]));
        rest = tail[close + 1..].trim_start();
        rest = match rest.strip_prefix(',') {
            Some(rest) => rest.trim_start(),
            None if rest.is_empty() => break,
            None => return None,
        };
    }
    Some(labels)
}

/// Read one JSON probe document for an engine pool figure.
fn json_kv_figure(document: &serde_json::Value) -> Option<ObservedKvCapacity> {
    // 1Cat-vLLM control-plane status (`GET /v1/1cat/status`, schema_version = "1cat-status/v1").
    // Never falls back to per-request context limits (`max_model_len`, `effective_max_context`).
    if document.get("schema_version").and_then(serde_json::Value::as_str) == Some("1cat-status/v1") {
        let kv = document.get("kv").and_then(serde_json::Value::as_object)?;
        if let Some(raw_capacity) = kv.get("capacity_tokens") {
            let tokens = raw_capacity.as_u64().filter(|tokens| *tokens > 0)?;
            return Some(ObservedKvCapacity {
                tokens,
                provenance: CapacityProvenance::Configured,
                evidence: format!(
                    "/v1/1cat/status schema_version=1cat-status/v1 kv.capacity_tokens={tokens}"
                ),
            });
        }
        let blocks_total = kv
            .get("blocks_total")
            .and_then(serde_json::Value::as_u64)
            .filter(|blocks| *blocks > 0)?;
        let block_size = kv
            .get("block_size")
            .and_then(serde_json::Value::as_u64)
            .filter(|size| *size > 0)?;
        let tokens = blocks_total.checked_mul(block_size)?;
        return (tokens > 0).then(|| ObservedKvCapacity {
            tokens,
            provenance: CapacityProvenance::Configured,
            evidence: format!(
                "/v1/1cat/status schema_version=1cat-status/v1 kv.blocks_total={blocks_total} kv.block_size={block_size} => {tokens} KV tokens"
            ),
        });
    }
    // SGLang server info: the engine's own maximum total token pool.
    if let Some(tokens) = document
        .get("max_total_num_tokens")
        .and_then(|value| value.as_u64())
        .filter(|tokens| *tokens > 0)
    {
        return Some(ObservedKvCapacity {
            tokens,
            provenance: CapacityProvenance::Configured,
            evidence: format!("max_total_num_tokens={tokens}"),
        });
    }
    // llama.cpp /props: each slot keeps its own KV cache, so the pool bound is
    // the slot count times the per-slot context.
    let slots = document
        .get("total_slots")
        .and_then(|value| value.as_u64())
        .filter(|slots| *slots > 0);
    let per_slot = document
        .get("n_ctx_per_seq")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            document
                .get("default_generation_settings")
                .and_then(|settings| settings.get("n_ctx"))
                .and_then(|value| value.as_u64())
        })
        .filter(|context| *context > 0);
    if let (Some(slots), Some(per_slot)) = (slots, per_slot) {
        let tokens = slots.checked_mul(per_slot)?;
        if tokens > 0 {
            return Some(ObservedKvCapacity {
                tokens,
                provenance: CapacityProvenance::Configured,
                evidence: format!("total_slots={slots} n_ctx_per_seq={per_slot} => {tokens} KV tokens"),
            });
        }
    }
    None
}

/// Read one backend metrics surface as probe evidence.
///
/// This is an idempotent read of a diagnostic endpoint, not a generation, and
/// it is never retried: a backend without the surface (or with a failing one)
/// simply contributes an explicit `probe_error`, which leaves the pool unknown.
///
/// A Prometheus surface is unbounded, so one snapshot keeps only the samples a
/// residency figure can be derived from — verbatim, because they are the
/// evidence — together with the total line count so a reader can see that the
/// body was filtered rather than truncated.
fn metric_line_name(line: &str) -> Option<&str> {
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let end = line
        .find(|c: char| c == '{' || c.is_whitespace())
        .unwrap_or(line.len());
    let name = &line[..end];
    (!name.is_empty()).then_some(name)
}

fn strict_retained_metric_line(line: &str) -> bool {
    matches!(
        metric_line_name(line),
        Some(
            RUNNING_REQUESTS
                | WAITING_REQUESTS
                | ONECAT_RUNNING_REQUESTS
                | ONECAT_WAITING_REQUESTS
                | ONECAT_KV_BLOCKS_TOTAL_METRIC
        )
    )
}

pub(crate) async fn metrics_evidence(
    client: &reqwest::Client,
    base_url: &str,
    authorize: impl Fn(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
) -> serde_json::Value {
    let path = "/metrics";
    let url = format!("{}{path}", base_url.trim_end_matches('/'));
    match authorize(client.get(url)).send().await {
        Ok(response) if response.status().is_success() => {
            let content_type = response
                .headers()
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .unwrap_or_default()
                .to_string();
            match response.text().await {
                Ok(text) => {
                    let total_lines = text.lines().count() as u64;
                    let retained_lines: Vec<&str> = text
                        .lines()
                        .filter(|line| {
                            let trimmed = line.trim();
                            strict_retained_metric_line(trimmed)
                                || metric_line(trimmed)
                                    .is_some_and(|(name, _)| KV_METRICS.contains(&name))
                        })
                        .collect();
                    serde_json::json!({
                        PROBE_BODY_KEY: {
                            "path": path,
                            "content_type": content_type,
                            "total_lines": total_lines,
                            "retained_lines": retained_lines,
                        },
                    })
                }
                Err(error) => serde_json::json!({
                    PROBE_BODY_KEY: { "path": path, "probe_error": error.to_string() },
                }),
            }
        }
        Ok(response) => serde_json::json!({
            PROBE_BODY_KEY: { "path": path, "probe_error": format!("HTTP {}", response.status()) },
        }),
        Err(error) => serde_json::json!({
            PROBE_BODY_KEY: { "path": path, "probe_error": error.to_string() },
        }),
    }
}

fn evidence_indicates_onecat(evidence: &[serde_json::Value]) -> bool {
    evidence.iter().any(|document| {
        probe_body_lines(document).into_iter().any(|line| {
            metric_line_name(line.trim()).is_some_and(|name| name.starts_with("onecat_"))
        }) || document
            .get("data")
            .and_then(serde_json::Value::as_array)
            .is_some_and(|rows| {
                rows.iter().any(|row| {
                    row.get("owned_by")
                        .and_then(serde_json::Value::as_str)
                        .is_some_and(|owner| {
                            let lower = owner.to_ascii_lowercase();
                            lower.contains("1cat") || lower.contains("onecat")
                        })
                })
            })
    })
}

/// Probe one HTTP inference backend's engine control plane directly in Rust:
///
/// - `GET /v1/models` (model serving limits / metadata; Anthropic queries `?limit=1000`)
/// - `GET /v1/sm70/acceleration` (1Cat-vLLM SM70 diagnostics)
/// - `GET /metrics` (Prometheus `vllm:cache_config_info` KV block geometry for
///   non-Strata/Anthropic backends)
///
/// Keeping engine telemetry and KV pool discovery in one shared control-plane
/// probe decouples KV slot awareness from the inference data-plane driver: both
/// pure-Rust HTTP providers and external `pi-ai` bridge runtimes inherit the
/// exact same `BackendCapabilitySnapshot` and `ResourceDomain` KV accounting.
pub(crate) async fn probe_http_backend(
    client: &reqwest::Client,
    profile: &ProviderProfile,
    base_url: &str,
    api_key: Option<&str>,
    scope: ProbeScope,
) -> Result<BackendCapabilitySnapshot> {
    let base_url = base_url.trim_end_matches('/');
    let mut evidence: Vec<serde_json::Value> = Vec::new();
    let protocol = profile.api_protocol();
    let models_path = crate::model_catalog::models_path(protocol);
    let mut models_req = crate::compat::apply_profile_auth(client.get(format!("{base_url}{models_path}")), profile, api_key);
    if protocol == crate::ApiProtocol::AnthropicMessages {
        models_req = models_req.query(&[("limit", "1000")]);
    } else if protocol == crate::ApiProtocol::GoogleGenerativeAi {
        models_req = models_req.query(&[("pageSize", "1000")]);
    }
    match models_req.send().await {
        Ok(response) if response.status().is_success() => {
            let value = crate::model_catalog::directory_json(response, 4 * 1024 * 1024).await?;
            evidence.push(if protocol == crate::ApiProtocol::GoogleGenerativeAi {
                crate::model_catalog::normalized_google_list(&value)?
            } else { value });
        }
        Ok(response) => {
            evidence.push(serde_json::json!({
                "probe_error": format!("HTTP {}", response.status()),
                "probe_endpoint": models_path,
                "probe_http_status": response.status().as_u16(),
            }));
        }
        Err(error) => {
            evidence.push(serde_json::json!({ "probe_error": error.to_string() }));
        }
    }
    if scope == ProbeScope::Full && matches!(profile.backend_family, BackendFamily::OneCat) {
        let diagnostics = crate::compat::apply_profile_auth(
            client.get(format!("{base_url}/v1/sm70/acceleration")),
            profile,
            api_key,
        )
        .send()
        .await;
        match diagnostics {
            Ok(response) => {
                let raw = response.text().await.unwrap_or_default();
                match serde_json::from_str::<serde_json::Value>(&raw) {
                    Ok(value) => evidence.push(value),
                    Err(_) => evidence.push(serde_json::json!({
                        "probe_error": "diagnostics response is not JSON",
                    })),
                }
            }
            Err(error) => {
                evidence.push(serde_json::json!({ "probe_error": error.to_string() }));
            }
        }
    }
    if scope == ProbeScope::Full && !matches!(
        profile.backend_family,
        BackendFamily::Strata | BackendFamily::Anthropic
    ) {
        evidence.push(
            metrics_evidence(client, base_url, |builder| {
                crate::compat::apply_profile_auth(builder, profile, api_key)
            })
            .await,
        );
    }
    if scope == ProbeScope::Full
        && (matches!(profile.backend_family, BackendFamily::OneCat)
            || (matches!(
                profile.backend_family,
                BackendFamily::OpenAiCompatible | BackendFamily::Vllm
            ) && discover_kv_capacity(&profile.backend_family, &evidence).is_none()
                && evidence_indicates_onecat(&evidence)))
        && let Ok(response) = crate::compat::apply_profile_auth(
            client.get(format!("{base_url}/v1/1cat/status")),
            profile,
            api_key,
        )
        .send()
        .await
        && response.status().is_success()
        && let Ok(value) = crate::model_catalog::directory_json(response, 4 * 1024 * 1024).await
        && value.get("schema_version").and_then(serde_json::Value::as_str) == Some("1cat-status/v1")
    {
        evidence.push(value);
    }
    let operations = classify_operations(&profile.backend_family, &evidence);
    let kv = discover_kv_capacity(&profile.backend_family, &evidence);
    Ok(BackendCapabilitySnapshot {
        capability_id: format!("{}/{}", profile.profile_id, profile.revision),
        provider_implementation_digest: profile.profile_id.clone(),
        backend_family: profile.backend_family.clone(),
        backend_build: None,
        transport: profile.transport,
        configuration_digest: None,
        engine_incarnation: profile.engine_incarnation.clone(),
        model_fingerprint: None,
        tokenizer_fingerprint: None,
        template_fingerprint: None,
        toolset_digest: None,
        operations,
        capacities: vec![
            CapacityEntry {
                pool: CapacityPool::Compute,
                unit: CapacityUnit::Requests,
                value: None,
                provenance: CapacityProvenance::Unknown,
            },
            kv.map(|observed| observed.entry()).unwrap_or(CapacityEntry {
                pool: CapacityPool::ContextKv,
                unit: CapacityUnit::Tokens,
                value: None,
                provenance: CapacityProvenance::Unknown,
            }),
        ],
        raw_evidence: evidence,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document(lines: &[&str]) -> serde_json::Value {
        serde_json::json!({ PROBE_BODY_KEY: { "retained_lines": lines } })
    }

    fn gauge(model: Option<&str>, engine: Option<&str>, value: &str) -> String {
        let mut labels = Vec::new();
        if let Some(model) = model { labels.push(format!("model_name=\"{model}\"")); }
        if let Some(engine) = engine { labels.push(format!("engine=\"{engine}\"")); }
        if labels.is_empty() {
            format!("{RUNNING_REQUESTS} {value}")
        } else {
            format!("{RUNNING_REQUESTS}{{{}}} {value}", labels.join(","))
        }
    }

    fn waiting(model: Option<&str>, engine: Option<&str>, value: &str) -> String {
        let mut labels = Vec::new();
        if let Some(model) = model { labels.push(format!("model_name=\"{model}\"")); }
        if let Some(engine) = engine { labels.push(format!("engine=\"{engine}\"")); }
        if labels.is_empty() {
            format!("{WAITING_REQUESTS} {value}")
        } else {
            format!("{WAITING_REQUESTS}{{{}}} {value}", labels.join(","))
        }
    }

    /// One sample must pair the request's own model at zero. A sample of
    /// another model describes that model, not this request.
    #[test]
    fn paired_zero_samples_of_the_requests_own_model_release_the_charge() {
        let document = document(&[
            &gauge(Some("fixture"), Some("0"), "0.0"),
            &waiting(Some("fixture"), Some("0"), "0"),
            &gauge(Some("other"), Some("0"), "0.0"),
            &waiting(Some("other"), Some("0"), "0"),
        ]);
        assert!(model_load(&document, "fixture").is_some());
        // Optional Prometheus sample timestamps and `}` inside quoted labels
        // must parse cleanly without stranding unknown compute occupancy.
        let timestamped_and_braced = self::document(&[
            &gauge(Some("fixture}v2"), Some("0"), "0.0 1734567890123"),
            &waiting(Some("fixture}v2"), Some("0"), "0 1734567890123"),
        ]);
        assert!(model_load(&timestamped_and_braced, "fixture}v2").is_some());
        let malformed_tail = self::document(&[
            &gauge(Some("fixture"), Some("0"), "0.0 1734567890123 extra"),
            &waiting(Some("fixture"), Some("0"), "0"),
        ]);
        assert!(model_load(&malformed_tail, "fixture").is_none());
    }

    /// An engine-scoped gauge counts the whole engine replica: its paired
    /// zeros are the engine's own in-flight report, which is this adapter's
    /// idle evidence for any request on that engine.
    #[test]
    fn engine_scoped_gauges_without_a_model_label_still_report_idle() {
        let engine_scoped = document(&[
            &gauge(None, Some("0"), "0.0"),
            &waiting(None, Some("0"), "0.0"),
        ]);
        // An unlabelled gauge is one engine-wide figure as well.
        let unlabelled = document(&[&gauge(None, None, "0"), &waiting(None, None, "0")]);
        assert!(model_load(&engine_scoped, "fixture").is_some());
        assert!(model_load(&unlabelled, "fixture").is_some());
    }

    /// A busy engine is counted, per model and in total. A missing pair, a
    /// repeated sample, an unparseable value and another model's data alone
    /// give no figure.
    #[test]
    fn busy_engines_are_counted_and_incomplete_samples_give_no_figure() {
        let busy = document(&[
            &gauge(Some("fixture"), Some("0"), "1"),
            &waiting(Some("fixture"), Some("0"), "0"),
        ]);
        assert_eq!(model_load(&busy, "fixture").unwrap().in_flight, 1);
        let missing_pair = document(&[&gauge(Some("fixture"), Some("0"), "0.0")]);
        assert!(model_load(&missing_pair, "fixture").is_none());
        let duplicated = document(&[
            &gauge(Some("fixture"), Some("0"), "0"),
            &gauge(Some("fixture"), Some("0"), "0"),
            &waiting(Some("fixture"), Some("0"), "0"),
        ]);
        assert!(model_load(&duplicated, "fixture").is_none());
        let unparseable = document(&[
            &gauge(Some("fixture"), Some("0"), "NaN"),
            &waiting(Some("fixture"), Some("0"), "0"),
        ]);
        assert!(model_load(&unparseable, "fixture").is_none());
        let foreign = document(&[
            &gauge(Some("other"), Some("0"), "0"),
            &waiting(Some("other"), Some("0"), "0"),
        ]);
        assert!(model_load(&foreign, "fixture").is_none());
        let mixed = document(&[
            &gauge(Some("fixture"), Some("0"), "0"),
            &waiting(Some("fixture"), Some("0"), "0"),
            &gauge(Some("fixture"), Some("1"), "0"),
            &waiting(Some("fixture"), Some("1"), "2"),
            &gauge(Some("other"), Some("0"), "3"),
        ]);
        let load = model_load(&mixed, "fixture").unwrap();
        assert_eq!((load.in_flight, load.engine_in_flight), (2, 5));
    }

    /// Cross-model switch idle checks require every served model/engine pair to
    /// be strictly 0/0, original model absent from `/metrics`, and a complete
    /// non-empty `/v1/models` list proving the original model is unloaded.
    /// 1Cat `onecat_requests_*` metrics work only when `vllm:num_requests_*` is
    /// absent; a busy `vllm:*` figure never falls back to 1Cat.
    #[test]
    fn cross_model_switch_and_onecat_idle_samples_require_strict_evidence() {
        let switched_idle = document(&[
            &gauge(Some("model-b"), Some("0"), "0.0"),
            &waiting(Some("model-b"), Some("0"), "0.0"),
            &gauge(Some("model-c"), Some("0"), "0.0"),
            &waiting(Some("model-c"), Some("0"), "0.0"),
        ]);
        assert!(model_load(&switched_idle, "model-a").is_none());
        let samples = engine_wide_load(&switched_idle, "model-a")
            .expect("all active models paired at zero should pass step 1");
        assert_eq!((samples.in_flight, samples.samples.len()), (0, 4));

        let switched_busy = document(&[
            &gauge(Some("model-b"), Some("0"), "1.0"),
            &waiting(Some("model-b"), Some("0"), "0.0"),
        ]);
        assert_eq!(engine_wide_load(&switched_busy, "model-a").unwrap().in_flight, 1);

        let switched_missing_pair = document(&[
            &gauge(Some("model-b"), Some("0"), "0.0"),
            &waiting(Some("model-b"), Some("0"), "0.0"),
            &gauge(Some("model-c"), Some("0"), "0.0"),
        ]);
        assert!(engine_wide_load(&switched_missing_pair, "model-a").is_none());

        let original_still_in_metrics = document(&[
            &gauge(Some("model-a"), Some("0"), "0.0"),
            &gauge(Some("model-b"), Some("0"), "0.0"),
            &waiting(Some("model-b"), Some("0"), "0.0"),
        ]);
        assert!(engine_wide_load(&original_still_in_metrics, "model-a").is_none());

        // Duplicate Prometheus label keys are malformed and must fail closed.
        let duplicate_model_label = document(&[
            "vllm:num_requests_running{model_name=\"model-b\",model_name=\"model-a\",engine=\"0\"} 0.0",
            "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0",
        ]);
        assert!(model_load(&duplicate_model_label, "model-b").is_none());
        assert!(engine_wide_load(&duplicate_model_label, "model-a").is_none());
        let duplicate_engine_label = document(&[
            "vllm:num_requests_running{model_name=\"model-b\",engine=\"0\",engine=\"1\"} 0.0",
            "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0",
        ]);
        assert!(model_load(&duplicate_engine_label, "model-b").is_none());
        assert!(engine_wide_load(&duplicate_engine_label, "model-a").is_none());

        // `/v1/models` validation: fail closed on empty, truncated, malformed, or still loaded.
        assert_eq!(
            model_absent_from_models_list(
                &serde_json::json!({"object": "list", "data": [{"id": "model-b"}]}),
                "model-a",
            ),
            Some(vec!["model-b".to_owned()])
        );
        assert!(model_absent_from_models_list(
            &serde_json::json!({"object": "list", "data": [{"id": "model-a"}, {"id": "model-b"}]}),
            "model-a",
        ).is_none());
        assert!(model_absent_from_models_list(
            &serde_json::json!({"object": "list", "data": []}),
            "model-a",
        ).is_none());
        assert!(model_absent_from_models_list(
            &serde_json::json!({"object": "list", "data": [{"id": "model-b"}], "has_more": false}),
            "model-a",
        ).is_some());
        for bad_has_more in [
            serde_json::json!(true),
            serde_json::json!("true"),
            serde_json::Value::Null,
            serde_json::json!(1),
        ] {
            assert!(model_absent_from_models_list(
                &serde_json::json!({"object": "list", "data": [{"id": "model-b"}], "has_more": bad_has_more}),
                "model-a",
            ).is_none());
        }
        assert!(model_absent_from_models_list(
            &serde_json::json!({"object": "list", "data": [{"id": ""}]}),
            "model-a",
        ).is_none());

        // Google pagination tokens: absent or empty string is complete; non-empty or malformed fails closed.
        let google_ok = normalize_idle_models_document(
            crate::ApiProtocol::GoogleGenerativeAi,
            serde_json::json!({"models": [{"name": "models/model-b"}], "nextPageToken": ""}),
        )
        .expect("empty Google nextPageToken should normalize");
        assert_eq!(
            model_absent_from_models_list(&google_ok, "model-a"),
            Some(vec!["model-b".to_owned()])
        );
        for bad_token in [
            serde_json::json!("page-2"),
            serde_json::Value::Null,
            serde_json::json!(123),
            serde_json::json!({"cursor": "x"}),
        ] {
            assert!(normalize_idle_models_document(
                crate::ApiProtocol::GoogleGenerativeAi,
                serde_json::json!({"models": [{"name": "models/model-b"}], "nextPageToken": bad_token}),
            ).is_none());
        }

        // 1Cat metrics work when vllm:* is absent, but busy vllm:* takes strict precedence.
        let onecat_only = document(&[
            "onecat_requests_running{model=\"model-b\"} 0",
            "onecat_requests_waiting{model=\"model-b\"} 0",
        ]);
        assert!(model_load(&onecat_only, "model-b").is_some());
        assert!(engine_wide_load(&onecat_only, "model-a").is_some());

        let vllm_busy_with_onecat_zero = document(&[
            &gauge(Some("model-b"), Some("0"), "1"),
            &waiting(Some("model-b"), Some("0"), "0"),
            "onecat_requests_running{model=\"model-b\"} 0",
            "onecat_requests_waiting{model=\"model-b\"} 0",
        ]);
        assert_eq!(model_load(&vllm_busy_with_onecat_zero, "model-b").unwrap().in_flight, 1);
        assert_eq!(engine_wide_load(&vllm_busy_with_onecat_zero, "model-a").unwrap().in_flight, 1);
    }

    #[tokio::test]
    async fn engine_load_over_http_handles_model_switch_and_native_provider() {
        use std::sync::{Arc, Mutex};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use crate::registry::ProviderRuntime as _;

        #[derive(Clone)]
        struct MockState {
            metrics: String,
            models_status: &'static str,
            models_body: String,
        }

        let state = Arc::new(Mutex::new(MockState {
            metrics: concat!(
                "vllm:num_requests_running{model_name=\"model-b\",engine=\"0\"} 0.0\n",
                "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0\n",
            )
            .to_owned(),
            models_status: "200 OK",
            models_body: r#"{"object":"list","data":[{"id":"model-b"}]}"#.to_owned(),
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_state = Arc::clone(&state);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let st = Arc::clone(&server_state);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let snap = st.lock().unwrap().clone();
                    let (status, content_type, body) = if first_line.starts_with("GET /metrics ") {
                        ("200 OK", "text/plain; version=0.0.4", snap.metrics)
                    } else if first_line.starts_with("GET /v1/models ") {
                        (snap.models_status, "application/json", snap.models_body)
                    } else {
                        ("404 Not Found", "text/plain", "not found".to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let base_url = format!("http://{addr}");
        let local = crate::local_provider::LocalModelProvider::new(base_url.clone(), "model-b".into());
        let native = crate::native_provider::NativeBackendProvider::new(
            crate::profile::native_backends::vllm(&base_url, "model-b", "fixture-domain"),
            None,
        )
        .unwrap();

        // 1. Model B idle 0/0 and /v1/models excludes model-a -> releases with dual evidence on both providers.
        for load in [
            local.engine_load("model-a").await.expect("local provider should confirm switched idle"),
            native.engine_load("model-a").await.expect("native provider should confirm switched idle"),
        ] {
            assert!(load.samples.iter().any(|s| s.contains("vllm:num_requests_running")));
            assert!(load.samples.iter().any(|s| s.contains("vllm:num_requests_waiting")));
            assert!(load.samples.iter().any(|s| s.contains("/v1/models") && s.contains("model-a") && s.contains("model-b")));
        }

        // 2. Model B busy (running=1) -> one request may still be the old one.
        state.lock().unwrap().metrics = concat!(
            "vllm:num_requests_running{model_name=\"model-b\",engine=\"0\"} 1.0\n",
            "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0\n",
        )
        .to_owned();
        assert_eq!(local.engine_load("model-a").await.unwrap().in_flight, 1);
        assert_eq!(native.engine_load("model-a").await.unwrap().in_flight, 1);

        // 3. Model B idle 0/0, but /v1/models still lists model-a -> must NOT release.
        {
            let mut st = state.lock().unwrap();
            st.metrics = concat!(
                "vllm:num_requests_running{model_name=\"model-b\",engine=\"0\"} 0.0\n",
                "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0\n",
            )
            .to_owned();
            st.models_body = r#"{"object":"list","data":[{"id":"model-a"},{"id":"model-b"}]}"#.to_owned();
        }
        assert!(local.engine_load("model-a").await.is_none());

        // 4. /v1/models empty list -> must NOT release.
        state.lock().unwrap().models_body = r#"{"object":"list","data":[]}"#.to_owned();
        assert!(local.engine_load("model-a").await.is_none());

        // 5. /v1/models HTTP 500 -> must NOT release.
        {
            let mut st = state.lock().unwrap();
            st.models_status = "500 Internal Server Error";
            st.models_body = "boom".to_owned();
        }
        assert!(local.engine_load("model-a").await.is_none());

        // 6. Nobody holds the port any more: whatever ran there has ended.
        server.abort();
        let _ = server.await;
        assert_eq!(local.engine_load("model-a").await.unwrap().engine_in_flight, 0);
    }

    #[test]
    fn onecat_status_v1_and_block_size_kv_discovery_ignore_context_windows() {
        let status_with_capacity = serde_json::json!({
            "schema_version": "1cat-status/v1",
            "effective_max_context": 131072,
            "max_model_len": 131072,
            "kv": {
                "block_size": 16,
                "blocks_free": 88927,
                "blocks_total": 88927,
                "capacity_tokens": 1_422_832
            }
        });
        let observed = discover_kv_capacity(&BackendFamily::OpenAiCompatible, &[status_with_capacity])
            .expect("1cat-status/v1 capacity_tokens should be discovered");
        assert_eq!(observed.tokens, 1_422_832);
        assert_eq!(observed.provenance, CapacityProvenance::Configured);
        assert!(observed.evidence.contains("/v1/1cat/status") && observed.evidence.contains("1422832"));

        // Missing capacity_tokens falls back to blocks_total * block_size.
        let status_blocks_only = serde_json::json!({
            "schema_version": "1cat-status/v1",
            "kv": { "block_size": 16, "blocks_total": 88927 }
        });
        let derived = discover_kv_capacity(&BackendFamily::OneCat, &[status_blocks_only])
            .expect("blocks_total * block_size should derive KV capacity");
        assert_eq!(derived.tokens, 1_422_832);
        assert_eq!(derived.provenance, CapacityProvenance::Configured);

        // Malformed/zero capacity_tokens fails closed instead of falling back; context ceilings are ignored.
        let bad_capacity = serde_json::json!({
            "schema_version": "1cat-status/v1",
            "kv": { "block_size": 16, "blocks_total": 88927, "capacity_tokens": 0 }
        });
        assert!(discover_kv_capacity(&BackendFamily::OneCat, &[bad_capacity]).is_none());
        let context_window_only = serde_json::json!({
            "schema_version": "1cat-status/v1",
            "effective_max_context": 131072,
            "max_model_len": 131072
        });
        assert!(discover_kv_capacity(&BackendFamily::OneCat, &[context_window_only]).is_none());

        // `onecat_kv_cache_blocks_total` requires explicit block_size, matches bound_model,
        // never guesses when unset, and never bypasses a malformed `1cat-status/v1` surface.
        let blocks_metrics = document(&[
            "onecat_kv_cache_blocks_total{model=\"qwen4-35b-a3b-cyber\"} 88927",
        ]);
        assert!(discover_kv_capacity_with_block_size(
            &BackendFamily::OpenAiCompatible,
            std::slice::from_ref(&blocks_metrics),
            None,
            Some("qwen4-35b-a3b-cyber"),
        ).is_none());
        let with_block = discover_kv_capacity_with_block_size(
            &BackendFamily::OpenAiCompatible,
            std::slice::from_ref(&blocks_metrics),
            Some(16),
            Some("qwen4-35b-a3b-cyber"),
        )
        .expect("explicit block_size + matching onecat_kv_cache_blocks_total should compute Configured capacity");
        assert_eq!(with_block.tokens, 1_422_832);
        assert_eq!(with_block.provenance, CapacityProvenance::Configured);

        // Foreign model block count must NOT apply to a different bound model.
        let foreign_only = document(&["onecat_kv_cache_blocks_total{model=\"small\"} 1000"]);
        assert!(discover_kv_capacity_with_block_size(
            &BackendFamily::OneCat,
            &[foreign_only],
            Some(16),
            Some("large"),
        ).is_none());
        // Engine-global unlabelled block metric works when unambiguous.
        let global_blocks = document(&["onecat_kv_cache_blocks_total 500"]);
        assert_eq!(
            discover_kv_capacity_with_block_size(&BackendFamily::OneCat, &[global_blocks], Some(16), Some("large"))
                .map(|o| o.tokens),
            Some(8_000)
        );
        // Malformed `1cat-status/v1` must fail closed and NOT fall back to `onecat_kv_cache_blocks_total`.
        let malformed_status = serde_json::json!({
            "schema_version": "1cat-status/v1",
            "kv": { "block_size": 16, "blocks_total": 88927, "capacity_tokens": 0 }
        });
        assert!(discover_kv_capacity_with_block_size(
            &BackendFamily::OneCat,
            &[malformed_status, blocks_metrics.clone()],
            Some(16),
            Some("qwen4-35b-a3b-cyber"),
        ).is_none());

        // Malformed KV block metric must NOT block valid paired-zero idle request release,
        // while malformed request metrics still fail closed.
        let malformed_kv_with_idle_req = document(&[
            "onecat_kv_cache_blocks_total{model=\"a\",model=\"b\"} 88927",
            "vllm:num_requests_running{model_name=\"model-b\",engine=\"0\"} 0.0",
            "vllm:num_requests_waiting{model_name=\"model-b\",engine=\"0\"} 0.0",
        ]);
        assert!(model_load(&malformed_kv_with_idle_req, "model-b").is_some());
        assert!(engine_wide_load(&malformed_kv_with_idle_req, "model-a").is_some());

        // Conflicting or duplicate-label block metrics fail closed.
        let conflicting = document(&[
            "onecat_kv_cache_blocks_total{model=\"a\"} 88927",
            "onecat_kv_cache_blocks_total{model=\"b\"} 40000",
        ]);
        assert!(discover_kv_capacity_with_block_size(&BackendFamily::OneCat, &[conflicting], Some(16), None).is_none());
        let dup_label = document(&[
            "onecat_kv_cache_blocks_total{model=\"a\",model=\"b\"} 88927",
        ]);
        assert!(discover_kv_capacity_with_block_size(&BackendFamily::OneCat, &[dup_label], Some(16), Some("a")).is_none());
    }

    #[tokio::test]
    async fn probe_http_backend_discovers_1cat_status_v1_and_ignores_404() {
        use std::sync::{Arc, Mutex, atomic::{AtomicUsize, Ordering}};
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        use crate::registry::ProviderRuntime as _;

        #[derive(Clone)]
        struct ProbeMock {
            models_body: String,
            metrics_status: &'static str,
            metrics_body: String,
            status_code: &'static str,
            status_body: String,
        }

        let mock = Arc::new(Mutex::new(ProbeMock {
            models_body: r#"{"object":"list","data":[{"id":"qwen4","owned_by":"1cat-vllm","max_model_len":131072}]}"#.to_owned(),
            metrics_status: "200 OK",
            metrics_body: "onecat_kv_cache_blocks_total{model=\"qwen4\"} 88927\n".to_owned(),
            status_code: "200 OK",
            status_body: serde_json::json!({
                "schema_version": "1cat-status/v1",
                "effective_max_context": 131072,
                "max_model_len": 131072,
                "kv": {
                    "block_size": 16,
                    "blocks_free": 88927,
                    "blocks_total": 88927,
                    "capacity_tokens": 1_422_832
                }
            })
            .to_string(),
        }));
        let status_hits = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_state = Arc::clone(&mock);
        let server_hits = Arc::clone(&status_hits);
        let server = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { break };
                let st = Arc::clone(&server_state);
                let hits = Arc::clone(&server_hits);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else { return };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let snap = st.lock().unwrap().clone();
                    let (status, content_type, body) = if first_line.starts_with("GET /v1/models ") {
                        ("200 OK", "application/json", snap.models_body)
                    } else if first_line.starts_with("GET /metrics ") {
                        (snap.metrics_status, "text/plain; version=0.0.4", snap.metrics_body)
                    } else if first_line.starts_with("GET /v1/1cat/status ") {
                        hits.fetch_add(1, Ordering::SeqCst);
                        (snap.status_code, "application/json", snap.status_body)
                    } else {
                        ("404 Not Found", "text/plain", "not found".to_owned())
                    };
                    let resp = format!(
                        "HTTP/1.1 {status}\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = socket.write_all(resp.as_bytes()).await;
                });
            }
        });

        let local = crate::local_provider::LocalModelProvider::new(format!("http://{addr}"), "qwen4".into());
        let snapshot = local.probe().await.expect("probe with 1cat-status/v1 should succeed");
        let kv = snapshot.capacity(CapacityPool::ContextKv).expect("ContextKv entry");
        assert_eq!(kv.value, Some(1_422_832));
        assert_eq!(kv.provenance, CapacityProvenance::Configured);
        assert_eq!(status_hits.load(Ordering::SeqCst), 1);

        // Even when /metrics is 404, owned_by="1cat-vllm" still triggers /v1/1cat/status discovery.
        mock.lock().unwrap().metrics_status = "404 Not Found";
        let snapshot_owned_by = local.probe().await.expect("owned_by 1cat should still query status");
        assert_eq!(snapshot_owned_by.capacity(CapacityPool::ContextKv).unwrap().value, Some(1_422_832));
        assert_eq!(status_hits.load(Ordering::SeqCst), 2);

        // When /v1/1cat/status returns 404 on a 1cat endpoint, probe still succeeds and leaves ContextKv Unknown.
        {
            let mut st = mock.lock().unwrap();
            st.status_code = "404 Not Found";
            st.status_body = "not found".to_owned();
        }
        let snapshot_404 = local.probe().await.expect("probe with 404 /v1/1cat/status should still succeed");
        let kv_404 = snapshot_404.capacity(CapacityPool::ContextKv).expect("ContextKv entry");
        assert_eq!(kv_404.value, None);
        assert_eq!(kv_404.provenance, CapacityProvenance::Unknown);
        assert_eq!(status_hits.load(Ordering::SeqCst), 3);

        // Plain non-1cat OpenAI endpoint must NOT send GET /v1/1cat/status at all.
        {
            let mut st = mock.lock().unwrap();
            st.models_body = r#"{"object":"list","data":[{"id":"qwen4","owned_by":"openai","max_model_len":131072}]}"#.to_owned();
            st.metrics_status = "404 Not Found";
            st.metrics_body.clear();
        }
        let snapshot_plain = local.probe().await.expect("plain OpenAI probe should succeed");
        assert_eq!(snapshot_plain.capacity(CapacityPool::ContextKv).unwrap().value, None);
        assert_eq!(status_hits.load(Ordering::SeqCst), 3, "non-1cat endpoint must not receive /v1/1cat/status");

        server.abort();
    }
}
