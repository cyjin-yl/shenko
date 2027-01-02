//! Continuous subject loop
//! Real S0/S1 step state machine. Never terminates on empty inbox.
//! Semantic wait hard-max 600s. Yields inference slot after each step.
//! A recorded provider-resource wait (capacity wait, 429) schedules a NEW
//! attempt of the same sealed step after a bounded cancellable delay instead
//! of ending the subject; unknown/lost dispatches and refusals still stop the
//! loop for reconciliation.
use crate::inbox::Inbox;
use crate::context_projection::{ContextPreparer, CorrectionInput, FrozenContextInput, estimate_payload_tokens, prepare_context_with_hooks, prepare_corrected_context, wait_for_context_preparer};
use crate::context_projection::wait_for_context_preparer_bounded;
use crate::context_projection::PreparerWait;
use crate::outbox::OutboxMessage;
use crate::quota_gate::{FrozenQuotaSelection, QuotaGate, QuotaRoute, QuotaRouteOwner, select_quota_route, subject_quota_dispatch_gate, observe_quota_response, release_unsent_quota, settle_quota_terminal};
use futures::future::{Either, select};
use shenko_identity::IdentityService;
use shenko_kernel::hooks::{HookPayload, HookPointId, HookRegistry, HookSnapshot};
use shenko_kernel::services::CognitionProjectionHandle;
use shenko_store::subject_request::{InferenceReselection, SubjectRequestAttempt, SubjectRequestState};
use shenko_types::commit::CommitRef;
use shenko_types::cognition::{
    CAP_ATTENTION_POLICY, CAP_IDLE_PERCEPTION, CAP_SUBJECT_FRAME, CapabilityDecision,
    CognitionProjection, ConstitutionChapter, ConstitutionDecision, ConstitutionProjectionMode,
};
use shenko_types::error::{ErrorScope, ProtocolError, RetryStrategy, ShenkoError};
use shenko_types::identity::{
    IdentityIntent, IdentityOutcome, IdentityProfile, IdentityProvenance, IdentityReceipt,
    IdentitySource,
};
use shenko_types::ids::{EntityId, LedgerSeq, RecordRevision};
use shenko_types::inbox::InboxEvent;
use shenko_types::object::{Digest, ObjectRef};
use shenko_types::output::OutputAction;
use shenko_types::subject::{
    AttentionPolicy, DelegationIntent, DialogueIntent, Disposition,
    EventDisposition, InferenceRetryFact, refusal_is_about_input, MemoryIntent, MemoryIntentKind, PendingObligation,
    PolicyIntent, PolicyKind, SemanticWait, SemanticWaitReceipt, SemanticWaitOutcome,
    StepDecision, SubjectBranchHead, SubjectRetryEvidence, SubjectStep, SubjectMode,
    SubjectStepState,
};
use std::sync::Arc;
use tracing::{debug, info, warn};

/// Recoverable S0 input, including the immutable request projection and original
/// event payloads. A list of UUIDs alone cannot reconstruct a result's dispositions.
#[derive(serde::Serialize, serde::Deserialize)]
struct FrozenStepInput {
    schema_version: u32,
    step_id: EntityId,
    step_no: u64,
    events: Vec<InboxEvent>,
    provider_binding: Option<shenko_broker::request::ProviderBinding>,
    /// Schema 15 freezes installed routes for explicit child profile selection.
    /// Absence in older S0 keeps its original-transport-only interpretation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    child_provider_bindings: Option<Vec<shenko_broker::request::ProviderBinding>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    offered_tools: Option<Vec<shenko_types::tool::OfferedTool>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    direct_input_ids: Vec<EntityId>,
    payload: shenko_broker::request::InferencePayload,
    context: FrozenContextInput,
    semantic_wait: Option<SemanticWait>,
    identity: Option<IdentityProfile>,
    identity_provider_revision: String,
    /// The wire request identity of this step's FIRST attempt. It is sealed
    /// before any send (S0), so a resumed step reuses the sealed
    /// identity instead of minting a fresh one for the same sealed request.
    request_id: EntityId,
    /// The hook graph this step's dispatch is bound to. Without a sealed
    /// graph the step cannot be admitted for dispatch: an absent hook runtime
    /// is a typed error, never a fabricated empty graph.
    hook_graph_ref: Option<ObjectRef>,
    /// The RESOLVED provider selection this request is sealed against. The
    /// selection is made BEFORE the seal: the plan states the exact
    /// account/profile/model the request will use and the revision of the
    /// binding that produced it, so a "pick another model" decision can
    /// never be applied after the request was sealed.
    provider_selection: ProviderSelection,
    /// The prepared contributions collected for this step. Their provenance
    /// (producer, version, artifact digest) reaches the raw call record
    /// through this seal.
    contributions: Vec<serde_json::Value>,
    /// Why each prepared contribution was not sent. An omission is data.
    contribution_omissions: Vec<serde_json::Value>,
    /// The token cost the contributions charged against this step's budget.
    contribution_tokens: u64,
    /// The durable obligations the subject is still carrying. They are read
    /// back into every later S0 until they are completed or cancelled.
    obligations: Vec<PendingObligation>,
    /// External effects whose outcome is still unknown, each with the case
    /// the subject may explicitly accept for now (X11).
    ///
    /// It is read at S0 and sealed with the request, so an acknowledgement at
    /// S1 can only name a case this step was actually shown. Absent in
    /// schema-12 plans, which simply carried no docket.
    #[serde(default)]
    reconciliation_docket: Vec<shenko_store::ReconciliationDocketEntry>,
    /// The subject's own attention (免打扰) decision in force for this step.
    attention: Option<AttentionPolicy>,
}

/// The resolved provider identity frozen with the request. Binding fields
/// come from the binding itself; optional quota evidence identifies the
/// pre-seal policy decision without changing an older seal's interpretation.
#[derive(serde::Serialize, serde::Deserialize)]
struct ProviderSelection {
    schema_version: u32,
    binding: Option<shenko_broker::request::ProviderBinding>,
    model: Option<String>,
    profile_id: Option<String>,
    profile_revision: Option<u32>,
    credential_fingerprint: Option<String>,
    resource_domain_id: Option<String>,
    serializer_revision: Option<u32>,
    /// Selection evidence for fresh subject S0. Historical seals retain
    /// their original binding and have no pre-seal quota decision.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quota: Option<FrozenQuotaSelection>,
}

/// Freeze the resolved provider selection. An absent broker yields an empty
/// selection: the step then has no transport and the dispatch refuses it —
/// it never invents one.
fn provider_selection(
    binding: Option<&shenko_broker::request::ProviderBinding>,
) -> ProviderSelection {
    let Some(binding) = binding else {
        return ProviderSelection {
            schema_version: 1,
            binding: None,
            model: None,
 profile_id: None,
            profile_revision: None,
 credential_fingerprint: None,
            resource_domain_id: None,
 serializer_revision: None,
            quota: None,
        };
    };
    let json = serde_json::to_value(binding).unwrap_or(serde_json::Value::Null);
    ProviderSelection {
        schema_version: 1,
        binding: Some(binding.clone()),
        model: Some(binding.model().to_owned()),
        profile_id: Some(binding.profile_id().to_owned()),
        profile_revision: Some(binding.profile_revision()),
        credential_fingerprint: json
            .get("credential_fingerprint")
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        resource_domain_id: json
            .pointer("/profile/resource_domain_id")
            .and_then(|value| value.as_str())
            .map(str::to_owned),
        serializer_revision: json
            .get("serializer_revision")
            .and_then(|value| value.as_u64())
            .map(|value| value as u32),
        quota: None,
}
}

fn read_sealed(
    store: &shenko_store::store::Store,
    object: &ObjectRef,
) -> Result<Vec<u8>, ShenkoError> {
    let bytes = store.cas.read_object(&object.digest)?;
    if object.locator.is_empty()
        || bytes.len() as u64 != object.bytes
        || shenko_types::object::Digest::blake3(&bytes) != object.digest
    {
        return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
    }
    Ok(bytes)
}

pub(crate) fn same_physical_model_endpoint(
    old: &shenko_broker::request::ProviderBinding,
    new: &shenko_broker::request::ProviderBinding,
) -> bool {
    use shenko_broker::request::ProviderBinding;
    match (old, new) {
        (
            ProviderBinding::Local {
                base_url: a,
                model: am,
                allow_invalid_certs: ac,
                serializer_revision: ar,
                ..
            },
            ProviderBinding::Local {
                base_url: b,
                model: bm,
                allow_invalid_certs: bc,
                serializer_revision: br,
                ..
            },
        ) => {
            a.trim_end_matches('/') == b.trim_end_matches('/')
                && am == bm
                && ac == bc
                && ar == br
        }
        (
            ProviderBinding::Anthropic {
                base_url: a,
                model: am,
                api_version: av,
                credential_fingerprint: af,
                serializer_revision: ar,
                ..
            },
            ProviderBinding::Anthropic {
                base_url: b,
                model: bm,
                api_version: bv,
                credential_fingerprint: bf,
                serializer_revision: br,
                ..
            },
        ) => {
            a.trim_end_matches('/') == b.trim_end_matches('/')
                && am == bm
                && av == bv
                && af == bf
                && ar == br
        }
        (
            ProviderBinding::Profile {
                profile: a,
                prepared: ap,
            },
            ProviderBinding::Profile {
                profile: b,
                prepared: bp,
            },
        ) => {
            // Frozen originals carry the metering of the exact receiver:
            // any difference in the sealed profile (serializer, transport,
            // auth, process generation, compat, etc.) or installed prepared
            // implementation is a different receiver, so its image charge
            // must be re-established, not inherited.
            a.matches(b) && ap == bp
        }
        _ => false,
    }
}

/// Scope a sealed `SubjectContextReselection.input_limit` to the physical model
/// endpoint that actually rejected the input. When the rejected correction's
/// ancestor chain spans multiple physical endpoints, only sealed estimates from
/// the rejecting endpoint bound subsequent attempts on that endpoint; switching
/// to another physical endpoint lifts the limit altogether. Fails closed
/// (conservatively retaining `constraint.input_limit`) whenever the current
/// binding or any required plan metadata in the chain is absent or unreadable.
pub(crate) fn scoped_rejected_input_limit(
    store: &shenko_store::store::Store,
    step: &SubjectStep,
    current_binding: Option<&shenko_broker::request::ProviderBinding>,
) -> Result<Option<u32>, ShenkoError> {
    let Some(constraint) = store.rejected_input_constraint(step)? else {
        return Ok(None);
    };
    let Some(current_binding) = current_binding else {
        return Ok(Some(constraint.input_limit));
    };
    let Some(root_ref) = constraint.input_plan_ref.as_ref() else {
        return Ok(Some(constraint.input_limit));
    };
    #[derive(serde::Deserialize)]
    struct SealedChainOrigin {
        parent_input_ref: ObjectRef,
    }
    #[derive(serde::Deserialize, Default)]
    struct SealedChainContext {
        #[serde(default)]
        correction_observation: Option<SealedChainOrigin>,
        #[serde(default)]
        estimated_input_tokens: Option<u32>,
    }
    #[derive(serde::Deserialize)]
    struct SealedChainPlan {
        #[serde(default)]
        provider_binding: Option<shenko_broker::request::ProviderBinding>,
        #[serde(default)]
        context: SealedChainContext,
    }
    let read_plan = |plan_ref: &ObjectRef| -> Option<SealedChainPlan> {
        let bytes = read_sealed(store, plan_ref).ok()?;
        serde_json::from_slice(&bytes).ok()
    };
    let Some(root) = read_plan(root_ref) else {
        warn!(
            step_id = %step.step_id,
            step_no = step.step_no,
            "failed to read rejected input plan; keeping rejected input_limit fail-closed"
        );
        return Ok(Some(constraint.input_limit));
    };
    let Some(rejected_binding) = root.provider_binding.as_ref() else {
        return Ok(Some(constraint.input_limit));
    };
    if !same_physical_model_endpoint(rejected_binding, current_binding) {
        return Ok(None);
    }

    // Current binding is the rejecting physical endpoint. Walk the bounded
    // correction chain so an ancestor sealed on a different physical endpoint
    // does not clamp this endpoint below its own smallest sealed estimate.
    let Some(mut smallest_on_endpoint) = root.context.estimated_input_tokens else {
        return Ok(Some(constraint.input_limit));
    };
    let mut saw_other_endpoint = false;
    let mut next_parent = root.context.correction_observation;
    let mut depth = 0u32;
    while let Some(origin) = next_parent {
        depth += 1;
        if depth > shenko_types::subject::MAX_PINNED_CONTROL_CORRECTIONS {
            return Ok(Some(constraint.input_limit));
        }
        let Some(ancestor) = read_plan(&origin.parent_input_ref) else {
            warn!(
                step_id = %step.step_id,
                step_no = step.step_no,
                "failed to read ancestor input plan in rejected correction chain; keeping rejected input_limit fail-closed"
            );
            return Ok(Some(constraint.input_limit));
        };
        let Some(ancestor_binding) = ancestor.provider_binding.as_ref() else {
            return Ok(Some(constraint.input_limit));
        };
        if same_physical_model_endpoint(ancestor_binding, current_binding) {
            let Some(ancestor_estimate) = ancestor.context.estimated_input_tokens else {
                return Ok(Some(constraint.input_limit));
            };
            smallest_on_endpoint = smallest_on_endpoint.min(ancestor_estimate);
        } else {
            saw_other_endpoint = true;
        }
        next_parent = ancestor.context.correction_observation;
    }

    let Some(endpoint_limit) = smallest_on_endpoint
        .checked_sub(1)
        .filter(|limit| *limit > 0)
    else {
        return Ok(Some(constraint.input_limit));
    };
    if saw_other_endpoint {
        Ok(Some(endpoint_limit))
    } else {
        Ok(Some(endpoint_limit.min(constraint.input_limit)))
    }
}

/// A re-bound seal keeps its content, so only a firm limit can refuse it.
fn rebind_input_limit(store: &shenko_store::store::Store, step: &SubjectStep,
    binding: &shenko_broker::request::ProviderBinding) -> Result<Option<u32>, ShenkoError> {
    if store.rejected_input_constraint(step)?.is_some_and(|constraint| constraint.best_effort) { return Ok(None); }
    scoped_rejected_input_limit(store, step, Some(binding))
}

fn reconciled_needs_capability_reseal(
    input: &FrozenStepInput,
    binding: &shenko_broker::request::ProviderBinding,
    live_capabilities: Option<&shenko_broker::request::ProviderCapabilities>,
) -> bool {
    let live_same_endpoint =
        live_capabilities.filter(|live| same_physical_model_endpoint(&live.binding, binding));
    if let Some(live) = live_same_endpoint {
        let caps_changed = input.context.capabilities.as_deref().is_none_or(|sealed| {
            sealed.max_context_tokens != live.max_context_tokens
                || sealed.vision != live.vision
        });
        if caps_changed {
            return true;
        }
    }
    let effective_max_images = live_same_endpoint
        .or(input.context.capabilities.as_deref())
        .and_then(|caps| caps.vision)
        .and_then(|vision| vision.max_images_per_request)
        .filter(|limit| *limit > 0);
    if let Some(limit) = effective_max_images {
        let image_count = input
            .payload
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .filter(|part| part.is_visual())
            .count();
        if image_count > limit as usize {
            return true;
        }
    }
    false
}

fn rebind_reconciled_input(
    input: &mut FrozenStepInput,
    new_binding: &shenko_broker::request::ProviderBinding,
    configured_max_tokens: Option<u64>,
    live_capabilities: Option<&shenko_broker::request::ProviderCapabilities>,
    persistent_limit: Option<u32>,
) -> Result<(), ShenkoError> {
    let has_images = input.payload.messages.iter().flat_map(|m| &m.parts).any(|p| p.is_visual());
    if has_images && !input.provider_binding.as_ref().is_some_and(|old| same_physical_model_endpoint(old, new_binding)) {
        return Err(ShenkoError::conflict("frozen images cannot be rebound to another endpoint or model"));
    }
    // The sealed metering basis: the patch size and image count the frozen
    // vision_tokens total was computed against, captured before live
    // capabilities overwrite the sealed declaration.
    let sealed_image_count = input.payload.messages.iter().flat_map(|m| &m.parts)
        .filter(|p| p.is_visual()).count();
    let sealed_patch_px = input.context.capabilities.as_deref()
        .and_then(|caps| caps.vision)
        .map(|vision| vision.patch_px);
    input.provider_binding = Some(new_binding.clone());
    if let Some(live) = live_capabilities
        .filter(|live| same_physical_model_endpoint(&live.binding, new_binding))
    {
        let mut refreshed = live.clone();
        refreshed.binding = new_binding.clone();
        input.context.capabilities = Some(Arc::new(refreshed));
    } else if let Some(caps) = input.context.capabilities.as_mut() {
        if same_physical_model_endpoint(&caps.binding, new_binding) {
            Arc::make_mut(caps).binding = new_binding.clone();
        } else {
            input.context.capabilities = None;
        }
    }
    let existing_quota = input.provider_selection.quota.take();
    input.provider_selection = provider_selection(Some(new_binding));
    input.provider_selection.quota = existing_quota;

    let quota_has_output_limit = input
        .provider_selection
        .quota
        .as_ref()
        .is_some_and(|selection| selection.max_output_tokens.is_some());
    if quota_has_output_limit {
        input.payload.max_tokens = Some(u64::from(input.context.reserved_output_tokens));
    } else {
        match configured_max_tokens {
            None => {
                input.payload.max_tokens = None;
            }
            Some(cap) => {
                if let Ok(cap_u32) = u32::try_from(cap)
                    && cap_u32 > 0
                    && cap_u32 <= input.context.reserved_output_tokens
                {
                    input.payload.max_tokens = Some(cap);
                    input.context.reserved_output_tokens = cap_u32;
                } else {
                    input.payload.max_tokens =
                        Some(u64::from(input.context.reserved_output_tokens));
                }
            }
        }
    }

    if let Some(max_images) = input
        .context
        .capabilities
        .as_ref()
        .and_then(|caps| caps.vision)
        .and_then(|vision| vision.max_images_per_request)
        .filter(|limit| *limit > 0)
    {
        crate::context_projection::enforce_max_images_on_messages(
            &mut input.payload.messages,
            max_images,
        );
    }
    // A changed patch size or a dropped image makes the frozen total describe
    // bytes that are no longer sent under the current capability: it can
    // undercharge a larger-raster image or overcharge retained ones.
    // Re-measure every retained image against the current patch size with
    // the same bounded validation admission used; an unchanged basis keeps
    // the exact sealed total.
    let current_patch_px = input.context.capabilities.as_deref()
        .and_then(|caps| caps.vision)
        .map(|vision| vision.patch_px);
    let retained_image_count = input.payload.messages.iter().flat_map(|m| &m.parts)
        .filter(|p| p.is_visual()).count();
    let vision_tokens = if has_images
        && (current_patch_px != sealed_patch_px || retained_image_count != sealed_image_count)
    {
        let patch_px = current_patch_px
            .ok_or_else(|| ShenkoError::conflict("rebound model lacks an image budget"))?;
        let mut charge: u64 = 0;
        for part in input.payload.messages.iter().flat_map(|m| &m.parts).filter(|p| p.is_visual()) {
            use shenko_broker::request::InferencePart;
            let pictures = match part {
                InferencePart::Image { bytes, .. } => vec![bytes],
                InferencePart::Video { frames, .. } => frames.iter().step_by(2).collect(),
                _ => vec![],
            };
            for bytes in pictures {
                let (width, height) = crate::context_projection::revalidated_image_dimensions(bytes)
                    .ok_or_else(|| ShenkoError::conflict("rebound image failed bounded revalidation"))?;
                charge = charge
                    .checked_add(
                        u64::from(width).div_ceil(u64::from(patch_px))
                            * u64::from(height).div_ceil(u64::from(patch_px)),
                    )
                    .ok_or_else(|| ShenkoError::conflict("rebound image charge overflow"))?;
            }
        }
        u32::try_from(charge)
            .map_err(|_| ShenkoError::conflict("rebound image charge overflow"))?
    } else {
        input.context.payload_layout.as_ref().map_or(0, |layout| layout.vision_tokens)
    };
    let estimate = estimate_payload_tokens(&input.payload, vision_tokens)
        .ok_or_else(|| ShenkoError::conflict("rebound image charge missing"))?;
    let previous = input.context.estimated_input_tokens.unwrap_or(estimate);
    let budget = input.context.budget_input_tokens.unwrap_or(previous)
        .saturating_add(estimate.saturating_sub(previous)).max(estimate);
    // The endpoint-scoped persistent per-(branch, step) rejected-input limit
    // bounds any re-seal's complete estimate on the same physical model
    // endpoint exactly as it bounds a freshly prepared input: a re-bind
    // refreshes the receiver, it does not outrun a sealed rejection on the
    // same endpoint.
    if persistent_limit.is_some_and(|limit| estimate > limit) {
        return Err(ShenkoError::conflict("rebound input exceeds the persistent rejected-input limit"));
    }
    let caps = input.context.capabilities.as_deref().and_then(|caps|
        crate::context_projection::input_model_caps(caps, input.context.reserved_output_tokens));
    let limit = if has_images {
        Some(caps.as_ref().and_then(|caps| caps.image_request_context())
            .ok_or_else(|| ShenkoError::conflict("rebound model lacks an image budget"))?)
    } else { caps.map(|caps| caps.max_context) };
    if limit.is_some_and(|limit| budget > limit) {
        return Err(ShenkoError::conflict("rebound input exceeds the current admission budget"));
    }
    input.context.estimated_input_tokens = Some(estimate);
    input.context.budget_input_tokens = Some(budget);
    Ok(())
}

fn step_retry_is_reconciled(
    store: &shenko_store::store::Store,
    step: &SubjectStep,
) -> Result<bool, ShenkoError> {
    if step.state != SubjectStepState::RetryPending {
        return Ok(false);
    }
    let Some(original_request_id) = step.active_request_id else {
        return Ok(false);
    };
    let Some(object) = step.retry_reason_ref.as_ref() else {
        return Ok(false);
    };
    let bytes = read_sealed(store, object)?;
    let evidence: SubjectRetryEvidence = serde_json::from_slice(&bytes)?;
    Ok(evidence.reconciled(Some(original_request_id)))
}

/// An active semantic wait continues the exact model that started it. Its
/// original S0 is the authority even after reopen with a different default or
/// quota policy. This pins a route, not spending permission: dispatch still
/// passes through the current quota policy and original send accounting.
fn semantic_wait_route(
    store: &shenko_store::Store,
    broker: Option<&shenko_broker::broker::BrokerHandle>,
    wait: &SemanticWait,
) -> Result<QuotaRoute, ShenkoError> {
    let input = shenko_store::sealed_json::select_fields(&read_sealed(store, &wait.context_ref)?,
        &["schema_version", "step_id", "provider_binding"])?;
    if !matches!(input.get("schema_version").and_then(serde_json::Value::as_u64), Some(12..=20))
        || input.get("step_id") != Some(&serde_json::to_value(wait.created_step_id)?)
    {
        return Err(ShenkoError::conflict("semantic wait origin does not identify its original S0"));
    }
    let value = input.get("provider_binding")
        .ok_or_else(|| ShenkoError::conflict("semantic wait origin has no provider binding"))?;
    if Digest::blake3(&serde_json::to_vec(value)?) != wait.model_binding_digest {
        return Err(ShenkoError::conflict("semantic wait origin provider binding digest differs"));
    }
    let binding: shenko_broker::request::ProviderBinding = serde_json::from_value(value.clone())
        .map_err(|_| ShenkoError::conflict("semantic wait origin has no executable provider binding"))?;
    let broker = broker.ok_or_else(|| ShenkoError::other(
        "capacity_blocked: semantic wait has no installed broker",
    ))?;
    let selected = if broker.binding() == &binding {
        // Keep the configured path's existing metadata semantics. No policy
        // or default has changed this binding, so no new probe is required.
        None
    } else {
        Some(broker.for_binding(&binding).map_err(|error| ShenkoError::conflict(format!(
            "semantic wait original provider is unavailable; wait preserved: {error:#}",
        )))?)
    };
    Ok(QuotaRoute { broker: selected, selection: None })
}

fn frozen_input(
    store: &shenko_store::store::Store,
    step: &SubjectStep,
) -> Result<FrozenStepInput, ShenkoError> {
    let object = step
        .input_plan_ref
        .as_ref()
        .ok_or_else(|| ShenkoError::conflict("recovery_blocked: missing frozen input"))?;
    let mut input: FrozenStepInput = serde_json::from_slice(&read_sealed(store, object)?)
        .map_err(|_| ShenkoError::conflict("recovery_blocked: obsolete/incomplete S0 protocol: explicit reconciliation/migration required"))?;
    // 13 adds the reconciliation docket. A schema-12 plan is still the same
    // sealed request; it simply carried no case the subject could accept, so
    // an acknowledgement naming a case at 12 is refused (old
    // bytes keep their old meaning).
    if !matches!(input.schema_version, 12..=20)
        || input.step_id != step.step_id
        || input.step_no != step.step_no
    {
        return Err(ShenkoError::conflict(
            "recovery_blocked: frozen input identity mismatch",
        ));
    }
    for (_, pictures) in input.payload.messages.iter_mut().flat_map(|message| &mut message.parts)
        .filter_map(shenko_broker::request::InferencePart::pictures_mut)
    {
        for picture in pictures {
            let sealed = picture.object().cloned();
            if sealed.is_some() != (input.schema_version >= NAMED_PICTURES_SCHEMA) {
                return Err(ShenkoError::conflict("recovery_blocked: pictures do not match S0 schema"));
            }
            if let Some(sealed) = sealed { picture.fill(read_sealed(store, &sealed)?); }
        }
    }
    if input.schema_version >= 14 {
        if object.store_namespace != "input_plans" || object.codec.name != "subject_step_input"
            || object.codec.major != input.schema_version
        {
            return Err(ShenkoError::conflict("recovery_blocked: schema-14 frozen input codec mismatch"));
        }
        input.context.payload_layout.as_ref()
            .ok_or_else(|| ShenkoError::conflict("recovery_blocked: schema-14 payload layout missing"))?
            .partitions(&input.payload)?;
    } else if input.context.payload_layout.is_some() || input.context.correction_observation.is_some() {
        return Err(ShenkoError::conflict("recovery_blocked: legacy input cannot interpret schema-14 projection metadata"));
    }
    match (input.schema_version, input.child_provider_bindings.as_deref()) {
        (15..=20, Some(bindings)) => crate::model_child::validate_child_provider_bindings(bindings)
            .map_err(|error| ShenkoError::conflict(format!("recovery_blocked: invalid frozen child routes: {error}")))?,
        (12..=14, None) => {},
        _ => return Err(ShenkoError::conflict("recovery_blocked: child routes do not match S0 schema")),
    }
    if input.context.capabilities.as_ref().is_some_and(|capabilities|
        input.provider_binding.as_ref() != Some(&capabilities.binding))
    {
        return Err(ShenkoError::conflict("recovery_blocked: frozen context capabilities/provider binding mismatch"));
    }
    if matches!(input.schema_version, 16 | 18 | 20) != input.provider_selection.quota.as_ref()
        .is_some_and(|selection| selection.max_output_tokens.is_some())
    {
        return Err(ShenkoError::conflict("recovery_blocked: output authorization differs from the frozen schema"));
    }
    if let Some(selection) = &input.provider_selection.quota
        && (selection.policy_id == EntityId::nil() || selection.decision_id == EntityId::nil()
            || selection.profile_id.trim().is_empty()
            || input.provider_selection.binding != input.provider_binding
            || match (selection.max_output_tokens, input.payload.max_tokens) {
                (Some(limit), payload_max) => {
                    payload_max != Some(u64::from(input.context.reserved_output_tokens))
                        || input.context.reserved_output_tokens == 0
                        || input.context.reserved_output_tokens > limit.get()
                }
                (None, Some(payload_max)) => {
                    payload_max != u64::from(input.context.reserved_output_tokens)
                }
                (None, None) => false,
            }
            || selection.effort.as_ref().is_some_and(|effort|
                effort.requested.trim().is_empty() || !effort.native.matches_native_options(&input.payload.native_options)))
    {
        return Err(ShenkoError::conflict("recovery_blocked: pre-seal quota selection differs from the frozen request"));
    }
    match (input.schema_version, &input.offered_tools) {
        (17..=20, Some(tools)) if tools.iter().map(shenko_types::tool::OfferedTool::declaration).eq(input.payload.tools.iter().cloned()) => (),
        (12..=16, None) => (),
        _ => return Err(ShenkoError::conflict("frozen tool declarations differ from the sealed request")),
    }
    Ok(input)
}

fn validate_resume(
    store: &shenko_store::store::Store,
    step: &SubjectStep,
) -> Result<Option<FrozenStepInput>, ShenkoError> {
    use SubjectStepState::*;
    let no_request = step.active_request_id.is_none() && step.active_attempt_id.is_none();
    match step.state {
        Planned if no_request => return Ok(None),
        Preparing if no_request => {}
        RetryPending => {
            let object = step
                .retry_reason_ref
                .as_ref()
                .ok_or_else(|| ShenkoError::conflict("recovery_blocked: missing retry evidence"))?;
            let evidence: SubjectRetryEvidence =
                serde_json::from_slice(&read_sealed(store, object)?)?;
            if step.active_attempt_id.is_some() || !evidence.valid_for_pending(step.active_request_id) {
                return Err(ShenkoError::conflict(
                    "recovery_blocked: invalid pending request evidence",
                ));
            }
        }
        AwaitingModel => {
            // A resumed step consults the durable receipts of its OWN
            // attempts. The terminal evidence decides whether the result
            // already exists, an unknown outcome is reconciled instead of
            // replayed, and a provably never-dispatched request may be armed
            // again under the same sealed identity. Nothing here starts a
            // second send on its own.
        }
        ResultRecorded if step.active_request_id.is_some() => {
            if step.model_result_ref.is_none() || step.model_outcome_ref.is_none() {
                return Err(ShenkoError::conflict(
                    "recovery_blocked: missing terminal model evidence; explicit migration required",
                ));
            }
        }
        _ => {
            return Err(ShenkoError::conflict(format!(
                "recovery_blocked: step {} is {:?}; reconcile original request/attempt before inference",
                step.step_id, step.state,
            )));
        }
    }
    frozen_input(store, step).map(Some)
}

/// Rebuild original main-request debt before any child or subject dispatch.
/// Reopening an AwaitingModel step later is too late: children already share
/// the newly started broker's physical capacity at that point.
pub fn restore_inference_accounting(store: &Arc<shenko_store::Store>, agent_id: EntityId,
    broker: &shenko_broker::broker::BrokerHandle) -> Result<(), ShenkoError>
{
    let _phase = shenko_store::timing::Phase::new("start.request_accounting");
    let (_, step) = store.load_subject(agent_id)?;
    let current = store.subject_request_attempts_for_step(agent_id, step.step_id)?;
    let retired = store.retired_inference_debts(agent_id)?;
    store.cas.read_objects_ahead(retired.iter().map(|(_, attempt)| &attempt.input_plan_ref));
    for (original, attempt) in current.into_iter().map(|attempt| (step.clone(), attempt)).chain(retired) {
        if attempt.agent_id != agent_id || original.step_id != attempt.step_id {
            return Err(ShenkoError::conflict("original request does not own its frozen step"));
        }
        if attempt.state == SubjectRequestState::Armed { continue; }
        // A historical attempt is restored from its OWN sealed S0. The step's
        // current plan may be a later reseal of the same step; the debt being
        // rebuilt is the one this attempt actually sent.
        let mut sealed = original.clone();
        sealed.input_plan_ref = Some(attempt.input_plan_ref.clone());
        let input = frozen_input(store, &sealed)?;
        let binding = input.provider_binding.clone()
            .ok_or_else(|| ShenkoError::conflict("original request has no frozen provider binding"))?;
        if Digest::blake3(&serde_json::to_vec(&input.payload)?) != attempt.payload_digest
            || Digest::blake3(&serde_json::to_vec(&input.provider_binding)?) != attempt.provider_binding_digest
        {
            return Err(ShenkoError::conflict("original request debt differs from its sealed S0"));
        }
        broker.register_recovered(Arc::new(crate::subject_receipt::SubjectReceiptSink {
            store: Arc::clone(store), agent_id, step_id: attempt.step_id,
            request_id: attempt.request_id, input_plan_ref: attempt.input_plan_ref,
            payload_digest: attempt.payload_digest, provider_binding_digest: attempt.provider_binding_digest,
            binding, payload: input.payload,
        })).map_err(|error| ShenkoError::conflict(format!("original request accounting recovery failed: {error:#}")))?;
    }
    Ok(())
}

/// The bounded pacing of one new attempt of a retry-pending step.
///
///
/// A recorded retry is a real resource wait: the successor is still the same
/// sealed step and no model output exists, so the wait must be visible and
/// cheap rather than a hot re-dispatch loop. The interval is derived from the
/// durable attempt count of that step, so the pacing follows the real attempt
/// history instead of treating every attempt as a first failure. It is not a
/// thought tick: nothing is inferred while waiting, and the semantic wait
/// deadline plays no part here.
/// The disposition of every selected event.
///
/// Every event the step selected is disposed, so the disposition index shows
/// what the subject did with each input — and what it did NOT do.
///
/// Record the disposition of every selected event (Issue #325 / Decision 0011 §4).
///
/// An event the model did not mention is recorded as `Deferred` with an
/// explicit system no-decision reason: the harness never presumes the subject
/// acknowledged or ignored an input it never spoke about, and the input stays
/// pending for review. An authored disposition always wins.
/// The reason the runtime writes when a selected event was left without a
/// disposition. The projection recognises it to tell the subject that a
/// returning event was deferred by the system, not by the subject.
pub(crate) const AUTO_DEFER_REASON: &str = "上一轮没来得及处理，先替你留着，不算忽略";
pub(crate) const LEGACY_AUTO_DEFER_REASON: &str =
    "本轮未明确处置；系统保留待复查，未推定主体决定忽略";
pub(crate) const DIRECT_NATIVE_TOOL_RESULT_SETTLED_REASON: &str =
    "直接原生工具回执已在本轮作为 tool_result 交付，自动完结";

pub(crate) fn is_system_auto_defer_reason(reason: Option<&str>) -> bool {
    matches!(
        reason,
        Some(AUTO_DEFER_REASON) | Some(LEGACY_AUTO_DEFER_REASON)
    )
}

fn dispositions_for_events(
    events: &[InboxEvent],
    authored: &mut std::collections::HashMap<EntityId, EventDisposition>,
    auto_defer_review_after: Option<chrono::DateTime<chrono::Utc>>,
    auto_acknowledge: impl Fn(&InboxEvent) -> bool,
    preserved_deferrals: &std::collections::HashMap<EntityId, EventDisposition>,
) -> Vec<EventDisposition> {
    events
        .iter()
        .map(|event| {
            authored.remove(&event.event_id).unwrap_or_else(|| {
                if let Some(prior) = preserved_deferrals.get(&event.event_id) {
                    EventDisposition {
                        event_id: event.event_id,
                        disposition: Disposition::Deferred,
                        reason: prior.reason.clone(),
                        priority: prior.priority,
                        review_after: auto_defer_review_after,
                    }
                } else if auto_acknowledge(event) {
                    EventDisposition {
                        event_id: event.event_id,
                        disposition: Disposition::Acknowledged,
                        reason: Some(DIRECT_NATIVE_TOOL_RESULT_SETTLED_REASON.to_string()),
                        priority: None,
                        review_after: None,
                    }
                } else {
                    EventDisposition {
                        event_id: event.event_id,
                        disposition: Disposition::Deferred,
                        reason: Some(AUTO_DEFER_REASON.to_string()),
                        priority: None,
                        review_after: auto_defer_review_after,
                    }
                }
            })
        })
        .collect()
}

/// One interactive batch produces at most one yield request per running
/// model child. The request is durable before the subject consumes the
/// messages, so a crash cannot lose the interruption or replay a send.
pub(crate) fn yield_model_children_for_interactive_events(
    native: Option<&Arc<crate::NativeChildService>>,
    events: &[InboxEvent],
) -> Result<usize, ShenkoError> {
    if !events.iter().any(InboxEvent::is_interactive) {
        return Ok(0);
    }
    let Some(native) = native else { return Ok(0); };
    native
        .request_model_child_yield("external interactive input arrived")
        .map_err(|error| ShenkoError::other(format!("child generation yield failed: {error:#}")))
}

/// Hold the events of a paused source out of the current step, and release
/// them again when the pause ends.
///
/// The subject's own attention decision (`[dnd]`) says
/// which ingress sources it does not want to look at right now. The harness
/// keeps that promise in the only way it can: those events do not enter this
/// window. The facts are not lost — a durable-lane input stays pending in the
/// store because it was never staged, and a channel input is still unacked
/// in its own ingress ledger — so the hold is a window decision, not a
/// deletion.
///
/// A pause that names no source covers every source. A pause whose review
/// time has passed is over, and the held facts are released into the next
/// step.
pub(crate) fn hold_paused_sources(
    state: &mut SubjectLoopState,
    events: Vec<InboxEvent>,
) -> Result<Vec<InboxEvent>, ShenkoError> {
    // Expiry is a durable subject fact, not a volatile timer callback. The
    // deterministic event id makes reopen/replay idempotent, while the
    // original queued inputs remain untouched until the subject handles them.
    state.store.ensure_subject_attention_expiry(state.agent_id)?;
    let policy = state.store.current_subject_attention(state.agent_id)?;
    let policy = policy.filter(|policy| {
        policy.effective_phase() == shenko_types::subject::AttentionPhase::Active
            && policy.review_after.is_none_or(|review_after| review_after > chrono::Utc::now())
    });

    let mut kept = Vec::with_capacity(events.len());
    for event in events {
        let task_id = ["task_id", "sender_task_id", "target_task_id"]
            .iter()
            .find_map(|key| event.payload.get(*key))
            .and_then(|value| serde_json::from_value::<EntityId>(value.clone()).ok());
        let held = policy.as_ref().is_some_and(|policy| {
            policy.holds_source(&event.source)
                && policy.applies_to_task(task_id)
                && !policy.penetrates(&event.source, task_id)
        });
        if held {
            // The durable queue is the only hold. A stopped incarnation or a
            // long pause must not lose inputs or grow an unbounded side buffer.
            state.store.retain_inbox_event(state.agent_id, &event)?;
        } else {
            kept.push(event);
        }
    }
    Ok(kept)
}

fn retry_pacing(attempts: usize) -> std::time::Duration {
    const BASE: std::time::Duration = std::time::Duration::from_millis(500);
    const CAP: std::time::Duration = std::time::Duration::from_secs(30);
    let doublings = attempts.saturating_sub(1).min(6) as u32;
    BASE.saturating_mul(1 << doublings).min(CAP)
}

/// 在同一分支和步骤中核查原始回执和已落盘的效果，再决定能否准入新请求。
enum RetryDecision {
    /// The step is not retry-pending, or a real resource wait may be paced.
    Continue(Option<(std::time::Duration, usize)>),
    /// 本次检查无法准入；监督器在现场变化或退避期满后重新核查。
    Stopped(ShenkoError),
    /// 主体和 broker 已一同收到停机请求，保留当前步骤供重启恢复。
    Shutdown,
}

fn retry_continuation(
    state: &mut SubjectLoopState,
    seal_at_entry: Option<&ObjectRef>,
    just_executed: bool,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<RetryDecision, ShenkoError> {
    let (head, step) = state.store.load_subject(state.agent_id)?;
    if step.state != SubjectStepState::RetryPending
        || step.step_id != state.step.step_id
        || head.branch_id != state.head.branch_id
        || head.controller_epoch != state.head.controller_epoch
        || head.software_generation != state.head.software_generation
        || head.next_step_id != state.head.next_step_id
    {
        return Ok(RetryDecision::Continue(None));
    }
    if state.store.open_subject_quiesce(state.agent_id)?.is_some() {
        return Ok(RetryDecision::Stopped(ShenkoError::conflict("subject pause requested at a retry boundary")));
    }
    let object = step.retry_reason_ref.as_ref().ok_or_else(|| ShenkoError::conflict("retry_pending step has no retry evidence"))?;
    let evidence: SubjectRetryEvidence = serde_json::from_slice(&read_sealed(&state.store, object)?)?;
    if step.active_attempt_id.is_some() || !evidence.valid_for_pending(step.active_request_id) {
        return Ok(RetryDecision::Stopped(ShenkoError::conflict("retry evidence differs from the active request")));
    }
    // The supervisor waits for the binding to change or for its own backoff;
    // this loop would only repeat the refusal.
    if just_executed && evidence.awaits_repair() {
        return Ok(RetryDecision::Stopped(ShenkoError::conflict("provider refused the credential or the route; waiting for a repair")));
    }
    let mut step = step;
    let lost = matches!(evidence.fact, InferenceRetryFact::DispatchLost { .. });
    if lost || evidence.reconciled(step.active_request_id) {
        let attempt = state.store.subject_request_attempt(evidence.request_id)?
            .ok_or_else(|| ShenkoError::conflict("original inference attempt missing"))?;
        if attempt.step_id != step.step_id || attempt.agent_id != state.agent_id || Some(&attempt.input_plan_ref) != step.input_plan_ref.as_ref() {
            return Err(ShenkoError::conflict("interrupted attempt differs from its frozen input"));
        }
        let receipt = crate::subject_receipt::read_terminal_result(&state.store, &attempt)
            .map_err(|error| ShenkoError::storage(format!("{error:#}")))?;
        // A confirmed rejection is verified against the active sealed receipt
        // before any re-dispatch, on the lost and the reconciled path alike:
        // an input refusal can land during the reconciliation transaction, after
        // the first read missed it, and a stale dispatch of the same payload
        // would re-enter the rejected endpoint.
        if attempt.latest_terminal().is_some_and(|terminal|
            terminal.outcome.pointer("/status/rejected/http_status").and_then(|v| v.as_u64())
                            .and_then(|status| u16::try_from(status).ok())
                            .is_some_and(shenko_types::subject::refusal_is_about_input))
            && !receipt.as_ref().is_some_and(|result|
                matches!(result.status, shenko_broker::request::InferenceStatus::Rejected { http_status } if refusal_is_about_input(http_status))
                    && result.termination.kind == shenko_broker::request::TerminationKind::TransportRejected)
        {
            return Ok(RetryDecision::Stopped(ShenkoError::conflict("rejection lacks a matching sealed terminal receipt")));
        }
        if let Some(result) = receipt.filter(|result| result.termination.kind != shenko_broker::request::TerminationKind::Unknown) {
            let input = frozen_input(&state.store, &step)?;
            if matches!(result.status, shenko_broker::request::InferenceStatus::Success) {
                admit_model_result(state, &input, &result, attempt.send_id)?;
                let seq = step.step_no;
                record_model_evidence(&state.store, &mut step, &head, seq, attempt.request_id, &result)?;
                state.step = step;
                state.head = head;
                return Ok(RetryDecision::Continue(Some((std::time::Duration::ZERO, 1))));
            }
            if matches!(result.status, shenko_broker::request::InferenceStatus::Rejected { http_status } if refusal_is_about_input(http_status)) {
                let binding = input.provider_binding.as_ref().ok_or_else(|| ShenkoError::conflict("missing rejected binding"))?;
                if result.termination.kind != shenko_broker::request::TerminationKind::TransportRejected
                    || !result.effective.matches_seal(binding, &input.payload)
                    || attempt.payload_digest != Digest::blake3(&serde_json::to_vec(&input.payload)?)
                    || attempt.provider_binding_digest != Digest::blake3(&serde_json::to_vec(binding)?)
                {
                    return Err(ShenkoError::conflict("rejection does not match the active sealed request"));
                }
                // One automatic reselection per (branch, step), on any route.
                // Each later one needs newly arrived interactive input.
                let limited = state.store.rejected_input_constraint(&step)?.is_some();
                if limited && state.store.refused_input_has_news(state.agent_id, &step)? {
                    reselect_inference(state, InferenceReselection::RejectedInput)?;
                    return Ok(RetryDecision::Continue(Some((std::time::Duration::ZERO, 1))));
                }
                // A plain 400 is routed by the binding the rejected request
                // actually hit, not by the current default: a default that
                // merely moved elsewhere is not a route change, and re-sending
                // to the same rejected endpoint is not a retry. Only the
                // dispatch path's own re-bind decisions count — the original
                // route no longer resolving, or the shared default needing a
                // capability re-seal.
                let changed = state.broker.as_ref().is_some_and(|broker| broker.serves_model(broker.binding().model())
                    && match input.provider_binding.as_ref() {
                        Some(binding) if broker.binding() == binding =>
                            reconciled_needs_capability_reseal(&input, broker.binding(), state.model_capabilities.as_deref()),
                        Some(binding) => broker.for_binding(binding).is_err(),
                        None => false,
                    });
                let correction = input.context.correction_observation.is_some();
                if limited && !changed {
                    return Ok(RetryDecision::Stopped(ShenkoError::conflict("provider rejected the replanned input; no further automatic reselection")));
                }
                // A plain input can be sealed again for the changed route.
                if correction || !changed {
                    reselect_inference(state, if correction && !limited { InferenceReselection::RejectedCorrection }
                        else { InferenceReselection::RejectedInput })?;
                    return Ok(RetryDecision::Continue(Some((std::time::Duration::ZERO, 1))));
                }
            }
        }
        if lost {
            step = state.store.reconcile_interrupted_inference(&head, &step, attempt.attempt_id)?;
        }
    }
    if let Some(broker) = &state.broker && !broker.accepts_submissions() {
        if broker.stop_requested() && cancel.is_cancelled() {
            return Ok(RetryDecision::Shutdown);
        }
        return Ok(RetryDecision::Stopped(ShenkoError::conflict("broker queue is closed; awaiting a usable runtime")));
    }
    if !lost && seal_at_entry.is_some_and(|seal| step.retry_reason_ref.as_ref() == Some(seal)) {
        return Ok(RetryDecision::Stopped(ShenkoError::conflict("sealed inference is waiting for a usable provider or a revised input")));
    }
    let attempts = state
        .store
        .subject_request_attempts_for_step(state.agent_id, step.step_id)?
        .len();
    let pacing = retry_pacing(attempts);
    state.head = head;
    state.step = step;
    Ok(RetryDecision::Continue(Some((pacing, attempts))))
}

pub const DEFAULT_MAX_OUTPUT_TOKENS: u64 = 8192;

/// A fresh S0's model view. The configured broker remains the registry and
/// recovery owner; context preparation reads the selected binding and only
/// capabilities observed for that exact binding.
struct PreparedSubjectModel {
    broker: shenko_broker::broker::BrokerHandle,
    capabilities: Option<Arc<shenko_broker::request::ProviderCapabilities>>,
    effort: Option<shenko_broker::effort::ProviderEffort>,
    max_tokens: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct StepToolErrorNotice {
    pub(super) step_no: u64,
    pub(super) tool_name: String,
    pub(super) reason: String,
}

fn tool_error_notices(
    step_no: u64,
    output: &shenko_types::output::ParsedOutput,
) -> Vec<StepToolErrorNotice> {
    output
        .controls
        .iter()
        .filter_map(|control| match &control.action {
            OutputAction::ToolError { reason } => Some(StepToolErrorNotice {
                step_no,
                tool_name: control
                    .tool_call
                    .as_ref()
                    .map(|call| call.name.clone())
                    .unwrap_or_else(|| "unknown".to_owned()),
                reason: reason.clone(),
            }),
            _ => None,
        })
        .collect()
}

pub struct SubjectLoopState {
    pub agent_id: EntityId,
    pub head: SubjectBranchHead,
    pub step: SubjectStep,
    pub inbox: Arc<Inbox>,
    /// Registered IM channel plugins: the reply grammar, reply-target
    /// resolution and ingress staging all bind through this boundary.
    pub channels: shenko_types::channel::ChannelRegistry,
    pub semantic_wait: Option<SemanticWait>,
    pub semantic_wait_receipt: Option<SemanticWaitReceipt>,
    pub store: Arc<shenko_store::store::Store>,
    pub broker: Option<shenko_broker::broker::BrokerHandle>,
    pub hooks: Option<Arc<HookRegistry>>,
    /// Explicit per-request output token ceiling. `None` (default) omits
    /// `max_tokens` on OpenAI-compatible wire payloads so reasoning models
    /// use the backend's full context window; protocols that require a numeric
    /// cap (e.g. Anthropic Messages) still supply their profile default.
    pub max_tokens: Option<u64>,
    pub(super) require_output_end: bool,
    /// Only provider-reported input usage of the previous committed result.
    pub(super) previous_input_tokens: Option<u32>,
    /// Heuristic projection count, never confused with provider usage.
    pub(super) previous_estimated_input_tokens: Option<u32>,
    pub(super) previous_window_id: Option<EntityId>,
    pub(super) previous_input_binding: Option<shenko_broker::request::ProviderBinding>,
    pub(super) model_capabilities: Option<Arc<shenko_broker::request::ProviderCapabilities>>,
    prepared_model: Option<PreparedSubjectModel>,
    pub(super) context_registry: Arc<shenko_context_policy::PolicyRegistry>,
    pub(super) context_preparer: Option<ContextPreparer>,
    pub(super) preparation_stop: tokio_util::sync::CancellationToken,
    pub(super) subject_stop: tokio_util::sync::CancellationToken,
    pub(super) context_history_cache: Arc<shenko_context_policy::HistoryProjectionCache>,
    /// Pinned for one step, after replaying all accepted S0 usage into this
    /// service instance. A hot replacement must replay before collection.
    pub(super) contribution_registry: Option<Arc<shenko_context_policy::ContributionRegistry>>,
    /// Rolling goals the subject is pursuing.
    pub goals: Vec<String>,
    /// External effects whose outcome is still unknown, as read at this
    /// step's S0. They are shown to the model and sealed with the request;
    /// nothing here resolves an effect or resends one (X11).
    pub reconciliation_docket: Vec<shenko_store::ReconciliationDocketEntry>,
    /// Outbound path for completed model output.
    pub outbox_tx: Option<tokio::sync::broadcast::Sender<OutboxMessage>>,
    /// Identity revision fixed for the current step. Reloaded only
    /// at the S0 boundary, so a change applies from the next step on.
    pub identity: Option<IdentityProfile>,
    pub identity_receipt: Option<IdentityReceipt>,
    pub(super) plugin_context: cordis_core::Context,
    identity_service: Arc<IdentityService>,
    /// The durable journal of a provider stream, when the installation wired
    /// one. Without it the subject keeps the ordinary non-streamed path.
    pub(super) stream_journal: Option<Arc<dyn shenko_broker::stream::StreamJournalSink>>,
    /// The reader surface of a provider stream, when one is installed.
    pub(super) stream_public: Option<Arc<dyn shenko_broker::stream::PublicStreamSink>>,
    /// The plugin-provided cognition read model. The subject depends on the
    /// typed interface, not on the awareness implementation.
    pub(super) cognition_projection: Option<Arc<dyn CognitionProjection>>,
    /// The installed quota strategy set.
    pub(super) quota_strategies: shenko_quota::QuotaStrategies,
    /// The notebook reminder this step's assembled request carries.
    pub(super) pending_reminder: Option<shenko_context_policy::RolloverReminder>,
    /// Interval-bounded logging for the subject path: one line per site per
    /// interval, never one per loop iteration. It survives across steps, so a
    /// spin cannot outrun its own rate limit.
    pub(super) log_throttle: crate::observability::SubjectLogThrottle,
    /// Wall-time bound for waiting on the owned context preparer, plus the
    /// backoff an expiry applies before the step is re-run.
    pub(super) context_preparer_watchdog: crate::observability::ContextPreparerWatchdog,
    pub(super) context_preparer_backoff: std::time::Duration,
    pub(super) context_preparer_shutdown_wait: std::time::Duration,
    pub(super) recent_rounds: crate::own_time::RecentRounds,
    /// Optional explicit override for constitution projection mode. When `None`,
    /// the subject reads the latest adopted `shenko.subject/constitution_mode`
    /// configuration from Store and defaults to `Auto`.
    pub(super) constitution_mode: Option<ConstitutionProjectionMode>,
    /// The wait the subject chose to be quiet in; it holds until that wait ends.
    pub(super) quiet_wait: Option<EntityId>,
    /// Set while it is actually quiet, by the committed step that settled.
    pub(super) quiet: Option<crate::own_time::Quiet>,
    /// Rejected tool calls (`OutputAction::ToolError`) from the immediately
    /// preceding committed step, surfaced on the next turn so the subject can
    /// inspect and remedy them instead of silently sleeping past a lost action.
    pub(super) last_step_tool_errors: Vec<StepToolErrorNotice>,
    /// Whether the immediately preceding step requested or held quiet sleep
    /// that was withheld/short-backed-off due to `ToolError`.
    pub(super) last_step_quiet_withheld: bool,
    /// Count of consecutive committed steps containing at least one `ToolError`,
    /// used to apply bounded backoff and prevent infinite spin loops.
    pub(super) consecutive_tool_error_steps: u32,
    /// Bounded O(1) sliding window of recent committed steps' reasoning presence
    /// and `tool_calls` empty-reasoning rate for structured telemetry.
    pub(super) reasoning_window: crate::observability::ReasoningWindowTracker,
}

impl SubjectLoopState {
    /// 从真实 head/唯一后继恢复；未知模型状态不允许重新发起推理。
    pub fn new(
        agent_id: EntityId,
        inbox: Arc<Inbox>,
        store: Arc<shenko_store::store::Store>,
        plugin_context: cordis_core::Context,
        channels: shenko_types::channel::ChannelRegistry,
    ) -> Result<Self, ShenkoError> {
        let (mut head, mut step) = store.load_subject(agent_id)?;
        // The previous incarnation may have failed after its step was prepared.
        // Finish that exact plan before anything below is read from the head.
        if step.state == SubjectStepState::ResultRecorded
            && blocking_subject_write(|| store.finish_prepared_step_commit(&head))?
        {
            (head, step) = store.load_subject(agent_id)?;
        }
        if !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused) {
            return Err(ShenkoError::conflict("subject controller is not runnable; explicit recovery required"));
        }
        if head.mode == SubjectMode::Paused && step.state != SubjectStepState::Planned {
            return Err(ShenkoError::conflict("paused subject has no planned boundary"));
        }
        let resumed_input = validate_resume(&store, &step)?;
        let identity_service = plugin_context
            .try_service::<IdentityService>()
            .map_err(|e| ShenkoError::other(format!("IDENTITY_PROVIDER_UNAVAILABLE: {e}")))?;
        let context_registry = plugin_context.try_service::<shenko_context_policy::PolicyRegistry>()
            .map_err(|e| ShenkoError::other(format!("CONTEXT_PROVIDER_UNAVAILABLE: {e}")))?;
        if resumed_input
            .as_ref()
            .is_some_and(|input| input.identity_provider_revision != identity_service.revision())
        {
            return Err(ShenkoError::conflict(
                "IDENTITY_PROVIDER_REVISION_MISMATCH: migrate/reconcile the sealed request before resuming",
            ));
        }
        let (previous_input_tokens, previous_input_binding, previous_estimated_input_tokens, previous_window_id, last_step_tool_errors) = if let Some(id) = head.committed_step_id {
            let previous = store
                .get_step(&head.branch_id, id)?
                .ok_or_else(|| ShenkoError::not_found("committed subject step"))?;
            if previous.state != SubjectStepState::Committed
                || previous.commit_ref != Some(head.committed_at)
            {
                return Err(ShenkoError::conflict("committed head/step mismatch"));
            }
            store.require_subject_raw_coverage(&head, &previous)?;
            let PreviousProjection { binding, estimated, window } = sealed_previous_projection(&store, &previous)?;
            let observed = observed_input_tokens(&store.recorded_model_outcome(&previous)?, binding.as_ref());
            let prev_errors = previous
                .decision_ref
                .as_ref()
                .and_then(|obj| read_sealed(&store, obj).ok())
                .and_then(|bytes| serde_json::from_slice::<StepDecision>(&bytes).ok())
                .map(|decision| tool_error_notices(previous.step_no, &decision.output))
                .unwrap_or_default();
            (observed, binding, estimated, window, prev_errors)
        } else {
            (None, None, None, None, Vec::new())
        };
        let identity = if step.state == SubjectStepState::Planned {
            store.latest_identity(agent_id)?
        } else {
            resumed_input.and_then(|input| input.identity)
        };
        let identity_receipt = head
            .committed_step_id
            .map(|id| store.identity_receipt(id))
            .transpose()?
            .flatten();
        let semantic_wait = store.semantic_wait(agent_id)?;
        let semantic_wait_receipt = head
            .committed_step_id
            .map(|id| store.semantic_wait_receipt(id))
            .transpose()?
            .flatten();
        let quota_strategies = crate::quota_strategies::installed(&plugin_context);
        let mut state = Self {
            agent_id,
            head,
            step,
            inbox,
            channels,
            semantic_wait,
            semantic_wait_receipt,
            store,
            broker: None,
            prepared_model: None,
            hooks: None,
            max_tokens: None,
            require_output_end: false,
            previous_input_tokens,
            previous_input_binding,
            previous_estimated_input_tokens,
            previous_window_id,
            model_capabilities: None,
            context_registry,
            context_preparer: None,
            preparation_stop: tokio_util::sync::CancellationToken::new(),
            subject_stop: tokio_util::sync::CancellationToken::new(),
            context_history_cache: Arc::new(shenko_context_policy::HistoryProjectionCache::default()),
            contribution_registry: None,
            goals: vec![],
            reconciliation_docket: vec![],
            outbox_tx: None,
            identity,
            identity_receipt,
            plugin_context,
            identity_service,
            stream_journal: None,
            stream_public: None,
            cognition_projection: None,
            quota_strategies,
            pending_reminder: None,
            log_throttle: crate::observability::SubjectLogThrottle::from_env(),
            context_preparer_watchdog: crate::observability::ContextPreparerWatchdog::from_env(),
            context_preparer_backoff: std::time::Duration::ZERO,
            context_preparer_shutdown_wait: std::time::Duration::from_millis(500),
            recent_rounds: crate::own_time::RecentRounds::default(),
            constitution_mode: None,
            quiet_wait: None,
            quiet: None,
            consecutive_tool_error_steps: u32::from(!last_step_tool_errors.is_empty()),
            last_step_tool_errors,
            last_step_quiet_withheld: false,
            reasoning_window: crate::observability::ReasoningWindowTracker::default(),
        };
        state.refresh_contributions()?;
        Ok(state)
    }

    fn refresh_contributions(&mut self) -> Result<(), ShenkoError> {
        let current = self.plugin_context
            .try_service::<shenko_context_policy::ContributionRegistry>().ok();
        if let Some(registry) = &current {
            if self.contribution_registry.as_ref().is_some_and(|old| Arc::ptr_eq(old, registry)) {
                return Ok(());
            }
            for step in self.store.sealed_subject_steps(&self.head.branch_id)? {
                let input = frozen_input(&self.store, &step)?;
                let seal = step.input_plan_ref.as_ref().expect("sealed step selected");
                if let Some(usage) = contribution_usage(&input, seal)? {
                    registry.record_usage(usage).map_err(|error| ShenkoError::conflict(error.to_string()))?;
                }
            }
        }
        self.contribution_registry = current;
        Ok(())
    }

    /// 即使运行时正在同步读取，也能从宿主信号线程取消准备器。
    pub fn with_preparation_stop(mut self, stop: tokio_util::sync::CancellationToken) -> Self {
        self.preparation_stop = stop;
        self
    }

    #[cfg(test)]
    pub(super) fn with_context_preparer_shutdown_wait(mut self, wait: std::time::Duration) -> Self {
        self.context_preparer_shutdown_wait = wait;
        self
    }

    pub fn with_broker(mut self, broker: shenko_broker::broker::BrokerHandle) -> Self {
        self.broker = Some(broker);
        self.prepared_model = None;
        self
    }

    pub(super) fn context_binding(&self) -> Option<&shenko_broker::request::ProviderBinding> {
        self.prepared_model.as_ref().map(|model| model.broker.binding())
            .or_else(|| self.broker.as_ref().map(|broker| broker.binding()))
    }

    pub(super) fn context_model_capabilities(&self)
        -> &Option<Arc<shenko_broker::request::ProviderCapabilities>>
    {
        match &self.prepared_model {
            Some(model) => &model.capabilities,
            None => &self.model_capabilities,
        }
    }

    pub(super) fn context_effort(&self) -> Option<shenko_broker::effort::ProviderEffort> {
        self.prepared_model.as_ref().and_then(|model| model.effort)
    }

    /// 为新交互 S0 启用模型显式结束行；已封存的请求使用自己的合同。
    pub fn with_output_end_required(mut self, required: bool) -> Self {
        self.require_output_end = required;
        self
    }

    pub fn with_max_tokens(mut self, max_tokens: Option<u64>) -> Self {
        self.max_tokens = max_tokens;
        self.prepared_model = None;
        self
    }

    pub(super) fn context_output_budget(&self) -> Option<u64> {
        self.prepared_model.as_ref().map_or(self.max_tokens, |model| model.max_tokens)
    }

    /// Initialize the real model/prompt binding before preparing a context
    /// window. The next step rechecks this same binding before it adopts input.
    pub fn bind_context_profile(&self) -> Result<Digest, ShenkoError> {
        let tools = crate::native_output::catalog(self)?.iter().map(shenko_types::tool::OfferedTool::declaration).collect::<Vec<_>>();
        crate::context_projection::bind_context_profile(self, &stable_system_prompt(self).text, &tools)
    }

    pub fn with_model_capabilities(mut self, capabilities: Option<shenko_broker::request::ProviderCapabilities>) -> Self {
        self.model_capabilities = capabilities.map(Arc::new);
        self.prepared_model = None;
        self
    }

    pub fn with_hooks(mut self, registry: Arc<HookRegistry>) -> Self {
        self.hooks = Some(registry);
        self
    }

    /// Override how installed constitution chapters are projected into the
    /// static `system_prompt` prefix (`auto`, `full`, or `layered`).
    pub fn with_constitution_mode(mut self, mode: ConstitutionProjectionMode) -> Self {
        self.constitution_mode = Some(mode);
        self
    }

    pub(super) fn effective_constitution_mode(&self) -> ConstitutionProjectionMode {
        if let Some(mode) = self.constitution_mode {
            return mode;
        }
        let Ok(adoptions) = self.store.config_adoptions("shenko.subject", "constitution_mode") else {
            return ConstitutionProjectionMode::Auto;
        };
        let Some(adoption) = adoptions
            .into_iter()
            .find(|a| a.consumer_id == "shenko-subject.constitution")
        else {
            return ConstitutionProjectionMode::Auto;
        };
        let Ok(Some(change)) = self.store.config_change_at_revision(
            "shenko.subject",
            "constitution_mode",
            adoption.adopted_revision,
        ) else {
            return ConstitutionProjectionMode::Auto;
        };
        let Some(reference) = change.desired_patch_ref.as_ref() else {
            return ConstitutionProjectionMode::Auto;
        };
        let Ok(bytes) = self.store.cas.read_object(&reference.digest) else {
            return ConstitutionProjectionMode::Auto;
        };
        serde_json::from_slice::<ConstitutionProjectionMode>(&bytes).unwrap_or_default()
    }

    /// Attach the plugin-provided cognition read model. Every installed unit's
    /// card travels as advisory material; capability bodies arrive only
    /// through their declared hook decisions.
    pub fn with_cognition_projection<P: CognitionProjection + 'static>(
        mut self,
        projection: Arc<P>,
    ) -> Self {
        self.cognition_projection = Some(projection as Arc<dyn CognitionProjection>);
        self
    }

    pub(super) fn cognition_projection(&self) -> Option<Arc<dyn CognitionProjection>> {
        self.cognition_projection.clone().or_else(|| {
            self.plugin_context
                .try_service::<CognitionProjectionHandle>()
                .ok()
                .map(|projection| Arc::clone(&projection.0))
        })
    }

    /// The subject's own role frame, when exactly one installed unit
    /// provides `cap.subject-frame`: its `unit_id@revision` for prompt
    /// provenance, with the body it speaks.
    ///
    /// Nothing installed → `None`, the compiled contract applies. Two
    /// distinct units providing it → `None` as well: which frame is in force
    /// is the subject's decision, so the harness keeps the compiled text and
    /// reports the ambiguity instead of picking one.
    pub(super) fn subject_frame_with(
        &self,
        decision: Option<&CapabilityDecision>,
    ) -> Option<(String, String)> {
        match decision {
            Some(CapabilityDecision::Installed { unit_id, revision, body }) => {
                Some((format!("{unit_id}@{revision}"), body.clone()))
            }
            Some(CapabilityDecision::Ambiguous { candidates }) => {
                warn!(
                    capability = CAP_SUBJECT_FRAME,
                    candidates = ?candidates,
                    "several units provide the subject frame; the compiled contract stays in force"
                );
                None
            }
            Some(CapabilityDecision::Absent) | None => None,
        }
    }

    /// The subject's own attention budget: how many inputs one step reads,
    /// and how long it waits for more.
    ///
    /// The numbers come from the installed unit that provides
    /// `cap.attention-policy`. The harness keeps only the bounds that
    /// prevent starvation — an upper limit on the batch, and a floor under
    /// the wait — so a policy can make the subject more or less attentive
    /// without ever making it deaf.
    #[cfg(test)]
    pub(super) fn attention_budget(&self) -> AttentionBudget {
        self.attention_budget_with(None)
    }

    pub(super) fn attention_budget_with(
        &self,
        decision: Option<&CapabilityDecision>,
    ) -> AttentionBudget {
        let mut budget = AttentionBudget::default();
        let Some(body) = decision.and_then(CapabilityDecision::body) else {
            return budget;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(body.trim()) else {
            // A policy that is prose rather than numbers is still a policy:
            // the harness keeps its own bounds and says so.
            return budget;
        };
        if let Some(max_events) = value.get("max_events_per_step").and_then(|v| v.as_u64()) {
            budget.max_events_per_step =
                (max_events as usize).clamp(1, MAX_STEP_EVENTS_LIMIT);
        }
        if let Some(idle_wait_ms) = value.get("idle_wait_ms").and_then(|v| v.as_u64()) {
            budget.idle_wait_ms = idle_wait_ms.clamp(MIN_IDLE_WAIT_MS, MAX_IDLE_WAIT_MS);
        }
        budget
    }

    pub(super) async fn attention_budget_for_hooks(
        &self,
        hooks: Option<&HookSnapshot>,
    ) -> AttentionBudget {
        let decision = crate::cognition_hooks::dispatch_capability(
            hooks,
            HookPointId::SUBJECT_ATTENTION_POLICY,
            CAP_ATTENTION_POLICY,
        )
        .await;
        self.attention_budget_with(decision.as_ref())
    }

    /// What the subject receives when no new external input arrived.
    ///
    ///
    /// The installed unit providing `cap.idle-perception` words it; the
    /// compiled sentence is the fallback. Idleness is a perception, not a
    /// command the runtime issues.
    pub(super) fn idle_perception_with(
        &self,
        decision: Option<&CapabilityDecision>,
    ) -> String {
        decision
            .and_then(CapabilityDecision::body)
            .map(str::to_string)
            .unwrap_or_else(|| crate::context_projection::IDLE_CONTINUATION_PROMPT.to_string())
    }

    pub(super) fn cognition_ambiguity_text(
        &self,
        decisions: [Option<&CapabilityDecision>; 3],
    ) -> String {
        let mut text = String::new();
        for (capability, decision) in [
            CAP_SUBJECT_FRAME,
            CAP_IDLE_PERCEPTION,
            CAP_ATTENTION_POLICY,
        ]
        .into_iter()
        .zip(decisions)
        {
            let Some(CapabilityDecision::Ambiguous { candidates }) = decision else {
                continue;
            };
            let candidates = candidates
                .iter()
                .map(|candidate| format!("{}@{}", candidate.unit_id, candidate.revision))
                .collect::<Vec<_>>()
                .join(", ");
            text.push_str(&format!(
                "\n有多个版本同时负责 {capability}：{candidates}。系统没替你选，目前还是先用内置默认版本；要不要停用或改掉其中几个，由你决定。\n"
            ));
        }
        text
    }

    /// Attach the outbound timeline broadcaster.
    pub fn with_outbox(mut self, tx: tokio::sync::broadcast::Sender<OutboxMessage>) -> Self {
        self.outbox_tx = Some(tx);
        self
    }

    /// Install the durable journal and the reader surface of a provider
    /// stream.
    ///
    /// The journal is the durable half: without it the subject keeps the
    /// ordinary path and the installation honestly reports that no stream is
    /// available. The public surface is optional — a headless node may
    /// journal a stream nobody is watching.
    pub fn with_stream_sinks(
        mut self,
        journal: Arc<dyn shenko_broker::stream::StreamJournalSink>,
        public: Option<Arc<dyn shenko_broker::stream::PublicStreamSink>>,
    ) -> Self {
        self.stream_journal = Some(journal);
        self.stream_public = public;
        self
    }
}

/// Run the continuous subject loop.
/// - Never stops for empty inbox
/// - S0: seal SubjectStep as Planned → Preparing
/// - AwaitingModel: real inference via broker
/// - S1: commit as Committed, record next_step_id
/// - Semantic wait: max 600s, same model, same thought stream
pub async fn run_subject_loop(
    state: SubjectLoopState,
    cancel: tokio_util::sync::CancellationToken,
) -> Result<(), ShenkoError> {
    run_subject_loop_owned(state, cancel, false, || true).await
}

/// A resident runtime owns ingress independently of a failed model instance.
/// Its supervisor keeps receiving durable facts while this serial incarnation
/// waits for reconciliation; only the runtime closes the shared inbox.
pub async fn run_subject_loop_retaining_inbox(
    state: SubjectLoopState,
    cancel: tokio_util::sync::CancellationToken,
    model_eligible: impl Fn() -> bool + Send,
) -> Result<(), ShenkoError> {
    run_subject_loop_owned(state, cancel, true, model_eligible).await
}

async fn run_subject_loop_owned(
    mut state: SubjectLoopState,
    cancel: tokio_util::sync::CancellationToken,
    retain_inbox: bool,
    model_eligible: impl Fn() -> bool + Send,
) -> Result<(), ShenkoError> {
    info!(agent_id=%state.agent_id, "subject loop started");
    // Admitted inputs this process could not decode. They stay durable and
    // unconsumed; this only remembers them so one bad row is journaled once
    // per open instead of on every step.
    let mut undecodable_inputs: std::collections::HashSet<shenko_types::ids::EntityId> =
        std::collections::HashSet::new();

    // Whether the current run of consecutive retries already wrote its one
    // durable journal fact. A retry streak is a degradation the subject can
    // read; each individual pacing interval is not a new fact.
    let mut retry_journaled = false;
    // The open retry streak: when it began, the last cause and the attempt
    // count. Only its first retry is journaled while it lasts; when the step
    // finally commits, the subject is told it was late and why.
    let mut retry_streak: Option<(chrono::DateTime<chrono::Utc>, String, usize)> = None;
    let mut retry_state_error = None;
    let result = loop {
        if cancel.is_cancelled() {
            info!("subject loop: shutdown");
            break Ok(());
        }

        // Resnapshot retries can otherwise spin indefinitely before Store
        // admission. Leave the original step and inbox with the supervisor.
        if !model_eligible() {
            break Err(shenko_types::authority::model_evidence_fenced("no fresh model usability evidence"));
        }
        if state.head.mode == SubjectMode::Paused {
            tokio::select! {
                _ = cancel.cancelled() => break Ok(()),
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
            let (head, step) = match state.store.load_subject(state.agent_id) {
                Ok(subject) => subject,
                Err(error) => break Err(error),
            };
            if !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
                || head.controller_epoch != state.head.controller_epoch
                || head.software_generation != state.head.software_generation
                || head.next_step_id != state.head.next_step_id
                || step.state != SubjectStepState::Planned
            {
                break Err(ShenkoError::conflict("paused subject changed; reopen and reconcile"));
            }
            state.head = head;
            state.step = step;
            continue;
        }

        if state.step.state == SubjectStepState::Planned {
            match state.store.pause_subject_at_boundary(&state.head) {
                Ok(Some(head)) => {
                    state.head = head;
                    info!(agent_id=%state.agent_id, "subject paused at a durable step boundary");
                    continue;
                }
                Ok(None) => {}
                Err(error) => break Err(error),
            }
            match crate::own_time::stay_quiet(&mut state).await {
                // Every tick passes the checks above again, so a pause, a
                // shutdown or a model change is never held up by the quiet.
                Ok(true) => continue,
                Ok(false) => {}
                Err(error) => break Err(error),
            }
        }

        let seq = state.step.step_no;
        let hook_registry = state
            .hooks
            .clone()
            .or_else(|| state.plugin_context.try_service::<HookRegistry>().ok());
        let hooks_ref = hook_registry.as_ref().map(|registry| registry.snapshot());

        // Collect available events — the subject's own attention budget
        // decides how much one step reads and how long it waits for more;
        // the harness only keeps the bounds.
        let budget = state.attention_budget_for_hooks(hooks_ref.as_ref()).await;
        let mut events = if state.step.state == SubjectStepState::Planned {
            // The whole per-step budget is read from the wake channel in one
            // drain, so a burst never leaves the dispatcher blocked on this
            // consumer's bounded buffer.
            let _wait = shenko_store::timing::Span::new("subject.inbox_wait");
            state
                .inbox
                .recv_batch(budget.max_events_per_step, budget.idle_wait_ms)
                .await
        } else {
            // Never consume new input into a recovered, already frozen step.
            vec![]
        };
        // Drain durable input without sending into this consumer's own bounded
        // channel. A backlog larger than inbox capacity must not block recovery.
        if state.step.state == SubjectStepState::Planned {
            // A wake is a projection, never the only copy. Persist before
            // selecting so an IM may displace background progress without
            // losing that progress. Durable ingress also bypasses a full wake
            // buffer, so a result burst cannot keep a new message behind it.
            let retained = events.iter().map(|event| state.store.retain_inbox_event(state.agent_id, event))
                .collect::<Result<Vec<_>, _>>();
            events = match retained { Ok(events) => events, Err(error) => break Err(error) };
            events.clear();
            let drain_limit = budget.max_events_per_step;
            // Rows this process already proved undecodable keep their position
            // in the bounded page; ask past them so they cannot starve readable
            // inputs. The bound keeps one pathological queue from widening the
            // read without limit.
            let durable_limit = drain_limit
                .saturating_add(undecodable_inputs.len())
                .min(MAX_STEP_EVENTS * 16);
            match if drain_limit == 0 {
                Ok(vec![])
            } else {
                state
                    .store
                    .pending_inbox_events(state.agent_id, durable_limit)
            } {
                Ok(rows) => {
                    if !rows.is_empty() {
                        debug!(count = rows.len(), "draining durable web inputs");
                    }
                    for (event_id, data) in rows {
                        // The widened read exists to see past undecodable rows;
                        // the selection budget itself is unchanged.
                        // One admitted row this binary cannot decode — a newer
                        // event kind after a downgrade, or a damaged payload —
                        // is an undecodable FACT, not a licence to stop the
                        // subject (X11). The original bytes stay
                        // durable and unconsumed, the skip is journaled as a
                        // bounded runtime fact, and unrelated work continues; a
                        // repaired reader picks the row up after the next open.
                        let event = match serde_json::from_str::<InboxEvent>(&data) {
                            Ok(event) => event,
                            Err(error) => {
                                if undecodable_inputs.insert(event_id) {
                                    state.store.journal_runtime_error(
                                        state.agent_id,
                                        shenko_store::RuntimeErrorContext {
                                            kind: "undecodable_inbox_input".into(),
                                            source_module: module_path!().into(),
                                            message: format!(
                                                "admitted inbox row {event_id} is not an InboxEvent this build reads: {error}"
                                            ),
                                            step_no: Some(seq),
                                            task_id: None,
                                            extra: serde_json::json!({
                                                "event_id": event_id.to_string(),
                                            }),
                                        },
                                    );
                                }
                                continue;
                            }
                        };
                        // A live wake may carry the same event. The persisted
                        // original owns its identity and payload, never the
                        // duplicate copy delivered by the volatile channel.
                        if let Some(existing) = events.iter_mut()
                            .find(|existing| existing.event_id == event.event_id)
                        {
                            *existing = event;
                        } else {
                            events.push(event);
                        }
                    }
                }
                Err(error) => break Err(error),
            }
            // Stable within each class: ingress kind is trusted classification,
            // not a priority claim inside external message text. The durable
            // query rotates deferred inputs by their last presentation commit.
            events.truncate(budget.max_events_per_step);
        }
        // An ingress replay may already be queued when ResultRecorded resumes S1.
        // Recheck L at consumption time so that stable IDs are never executed twice.
        let filtered = events
            .into_iter()
            .map(|event| {
                // A wake may have been delivered before cancellation committed.
                // This removes known withdrawals before attention holds them;
                // Store staging rechecks atomically for a later cancellation.
                if state.store.event_withdrawn_before_presentation(state.agent_id, event.event_id)? {
                    return Ok(None);
                }
                state
                    .store
                    .event_disposition_commit(state.agent_id, event.event_id)
                    .map(|commit| if commit.is_none() { Some(event) } else { None })
            })
            .collect::<Result<Vec<_>, _>>();
        events = match filtered {
            Ok(events) => events.into_iter().flatten().collect(),
            Err(error) => break Err(error),
        };
        // The subject's own attention decision holds a source out of this
        // window. The facts are not lost: they are held durably and come back
        // when the pause ends (AW14). The harness does not decide
        // what the subject does not want to see — it only keeps the fact.
        events = match hold_paused_sources(&mut state, events) {
            Ok(events) => events,
            Err(error) => break Err(error),
        };
        // Only an input that actually enters this window may interrupt the
        // subject's background work. A source the subject itself paused is
        // held out above, so it must not yield a running child either: the
        // interruption is a scheduling decision about THIS window, not a
        // side effect of a message the subject chose not to look at.
        let native = state.plugin_context.try_service::<crate::NativeChildService>().ok();
        if let Err(error) = yield_model_children_for_interactive_events(native.as_ref(), &events) {
            break Err(error);
        }
        // 活动步骤可以在恢复时读回原终局，或自行核对后开启新推理。
        if state.step.state == SubjectStepState::RetryPending {
            match retry_continuation(&mut state, None, false, &cancel) {
                Ok(RetryDecision::Shutdown) => break Ok(()),
                // Selection was closed when this iteration drained the inbox.
                // Start it again so interactive arrivals join the reopened page.
                Ok(RetryDecision::Continue(_)) if state.step.state == SubjectStepState::Planned => continue,
                Ok(RetryDecision::Continue(_)) => {}
                Ok(RetryDecision::Stopped(fault)) => break Err(fault),
                Err(error) => break Err(error),
            }
        }
        // Execute one subject step (S0 → AwaitingModel → Committed)
        let retry_seal_at_entry = state.step.retry_reason_ref.clone();
        let executed_step_id = state.step.step_id;
        let outcome = Box::pin(execute_step_with_hooks(
            seq, &events, &mut state, &cancel, hooks_ref.as_ref(),
        )).await;
        if !model_eligible() {
            break outcome.map(|_| ());
        }
        // The DURABLE step state decides continuation, not the error text. A
        // retry-pending step whose sealed evidence permits another attempt is
        // a real resource wait: the same serial step is re-attempted under a
        // new request identity after a bounded, cancellable delay, and the
        // unique successor/head stay untouched. Any other failure (unknown
        // outcome, refused provider, unreadable state) still stops the loop
        // for reconciliation, and no new successor is invented here.
        let retry = match retry_continuation(&mut state, retry_seal_at_entry.as_ref(), true, &cancel) {
            Ok(retry) => retry,
            Err(unreadable) => {
                journal_retry_settlement(
                    &state, seq, executed_step_id, &outcome, retry_streak.take(),
                );
                break Err(match outcome {
                    Err(primary) => {
                        // A failed recovery read supplements the original
                        // error; it cannot replace its type or its details.
                        retry_state_error = Some(("durable retry state unreadable", unreadable));
                        primary
                    }
                    Ok(_) => unreadable,
                });
            }
        };
        let retry = match retry {
            RetryDecision::Continue(pacing) => pacing,
            RetryDecision::Shutdown => {
                journal_retry_settlement(&state, seq, executed_step_id, &outcome, retry_streak.take());
                // 停机只阻止下一次重试，不能吞掉本次执行的原始错误。
                break outcome.map(|_| ());
            }
            // The durable retry fact forbids another attempt. Stopping here
            // keeps the original request and its unknown debt; falling
            // through would arm a second request for the same sealed step.
            RetryDecision::Stopped(fault) => {
                journal_retry_settlement(
                    &state, seq, executed_step_id, &outcome, retry_streak.take(),
                );
                break Err(match outcome {
                    Err(primary) => {
                        retry_state_error = Some(("retry stopped by sealed evidence", fault));
                        primary
                    }
                    Ok(_) => fault,
                });
            }
        };
        if let Some((pacing, attempts)) = retry {
            let reason = retry_reason_summary(&state, retry_seal_at_entry.as_ref())
                .unwrap_or_else(|| outcome.as_ref().err().map_or_else(
                    || "retry scheduled without a readable cause".to_owned(), ToString::to_string));
            let started = retry_streak.as_ref().map_or_else(chrono::Utc::now, |streak| streak.0);
            retry_streak = Some((started, reason.clone(), attempts));
            // 已按原请求记录停机观察。继续跟踪重试，只有确实没有接续时才另记错误。
            let shutdown_observed = outcome.is_ok() && reason.starts_with("INFERENCE_OBSERVATION_STOPPED:");
            if !retry_journaled && !shutdown_observed {
                retry_journaled = true;
                state.store.journal_runtime_error(
                    state.agent_id,
                    shenko_store::RuntimeErrorContext {
                        kind: "subject_retry".into(),
                        source_module: module_path!().into(),
                        message: format!("subject step {seq} retry pending: {reason}"),
                        step_no: Some(seq),
                        task_id: None,
                        extra: serde_json::json!({
                            "step_id": state.step.step_id,
                            "attempts": attempts,
                            "pacing_ms": u64::try_from(pacing.as_millis()).unwrap_or(u64::MAX),
                        }),
                    },
                );
            }
            info!(
                seq,
                attempts,
                pacing_ms = u64::try_from(pacing.as_millis()).unwrap_or(u64::MAX),
                reason = %reason,
                "durable retry pending; continuing the same sealed subject step"
            );
            tokio::select! {
                _ = cancel.cancelled() => {
                    journal_retry_settlement(
                        &state, seq, executed_step_id, &outcome, retry_streak.take(),
                    );
                    break Ok(());
                }
                _ = tokio::time::sleep(pacing) => {}
            }
            continue;
        }
        retry_journaled = false;
        journal_retry_settlement(&state, seq, executed_step_id, &outcome, retry_streak.take());
        if let Err(error) = outcome {
            // 失败或结果未知后关闭本运行器；不能在旧内存状态中造一个新步骤。
            break Err(error);
        }

        // Yield inference slot to children — cooperative multitasking.
        tokio::task::yield_now().await;
    };

    // 先取消仍在为后续步骤预备的只读工作，再做退出记录与收件箱结算。
    crate::context_projection::stop_context_preparer(&mut state).await;
    // A Store boundary can refuse an in-progress pass after this writer's
    // owner explicitly closed admission. Preserve the durable step as-is;
    // cancellation alone, another writer's closure, an Unknown result or a
    // failed recovery read cannot turn an actual error into a graceful stop.
    let result = if cancel.is_cancelled() && retry_state_error.is_none()
        && result.as_ref().err().is_some_and(|error|
            error.is_runtime_admission_closed_for(state.store.capabilities().incarnation))
    {
        info!("subject loop: local runtime admission closed during shutdown");
        Ok(())
    } else {
        result
    };

    // Every error that stops the loop is a durable runtime fact the subject
    // can later read through errors.read. The journal write is
    // fail-soft: it never masks or replaces the original error.
    // The resident supervisor owns one combined model outage fact, including
    // Cancelled/NeverDispatched which surfaces here as an untyped error.
    if let Err(error) = &result && (model_eligible() || retry_state_error.is_some()
        || matches!(error, ShenkoError::Storage(_) | ShenkoError::Io(_) | ShenkoError::RuntimeAdmissionClosed { .. })
        || matches!(error, ShenkoError::Protocol(p) if p.scope == shenko_types::error::ErrorScope::Writer)) {
        journal_subject_loop_error(&state, error, retry_state_error.as_ref());
    }
    // Keeping Arc<Inbox> in main must not leave a dead consumer accepting input.
    if !retain_inbox { state.inbox.close().await; }
    info!("subject loop terminated");
    result
}

/// 自动核对不会覆盖原始观察。只沿同一请求的封存引用回读一次。
fn retry_reason_summary(state: &SubjectLoopState, seal_at_entry: Option<&ObjectRef>) -> Option<String> {
    let read = |seal| serde_json::from_slice::<SubjectRetryEvidence>(&read_sealed(&state.store, seal).ok()?).ok();
    let evidence = state.step.retry_reason_ref.as_ref().and_then(read).or_else(|| seal_at_entry.and_then(read))?;
    let reason = match evidence.fact {
        InferenceRetryFact::NeverDispatched => "previous attempt was never dispatched".into(),
        InferenceRetryFact::ProviderRejected { http_status } => format!("provider rejected previous attempt with HTTP {http_status}"),
        InferenceRetryFact::DispatchLost { reason } => reason,
        InferenceRetryFact::OperatorReconciled { reason } => format!("operator reconciled previous attempt: {reason}"),
        InferenceRetryFact::RuntimeReconciled { dispatch_lost_ref, .. } => {
            let lost = read(&dispatch_lost_ref)?;
            if lost.request_id != evidence.request_id { return None; }
            let InferenceRetryFact::DispatchLost { reason } = lost.fact else { return None };
            reason
        }
    };
    let reason = reason.trim();
    (!reason.is_empty()).then(|| reason.chars().take(512).collect())
}

/// 同号步骤可能来自其他恢复路径。必须由原步骤退役时的封存记录证明接续关系。
fn inference_replanned(state: &SubjectLoopState, step_no: u64, original: EntityId, replacement: EntityId) -> bool {
    let Ok(Some(retired)) = state.store.get_step(&state.head.branch_id, original) else { return false };
    if retired.state != SubjectStepState::Retired || retired.step_no != step_no { return false; }
    let Some(seal) = retired.retry_reason_ref else { return false };
    if seal.codec.name != "SubjectInferenceReselection" { return false; }
    let Ok(bytes) = read_sealed(&state.store, &seal) else { return false };
    #[derive(serde::Deserialize)]
    struct Reselection { step_id: EntityId, next_step_id: EntityId }
    serde_json::from_slice::<Reselection>(&bytes).is_ok_and(|r| r.step_id == original && r.next_step_id == replacement)
}

/// 记录重试的封存步骤如何结束。只有 execute 返回的真实 CommitRef，或持久
/// head 精确推进到该 step，才能证明已提交；被干净退役并由同步骤号替换步骤
/// 接续的重启恢复按正常重规划记录，不误报为红色未提交告警；`Ok(None)` 和未
/// 提交的错误在没有替换步骤或提交时仍保持未提交。head 无法读取时只记录 unconfirmed。
fn journal_retry_settlement(
    state: &SubjectLoopState,
    step_no: u64,
    executed_step_id: EntityId,
    outcome: &Result<Option<CommitRef>, ShenkoError>,
    retry: Option<(chrono::DateTime<chrono::Utc>, String, usize)>,
) {
    enum Settlement {
        Committed(CommitRef),
        Replanned { replacement_step_id: EntityId },
        Uncommitted,
    }
    let Some((started, last_reason, attempts)) = retry else {
        return;
    };
    let waited_secs = (chrono::Utc::now() - started).num_seconds().max(0);
    // PostEffect 钩子或后续调度可能在 S1 已提交后返回 Err。此时仍以持久
    // head 的精确 step id 为准，不能把真实提交误报成未提交。
    let settlement = match outcome {
        Ok(Some(commit_ref)) => Settlement::Committed(*commit_ref),
        _ => match state.store.load_subject(state.agent_id) {
            Ok((head, _))
                if head.committed_step_no >= step_no
                    && head.committed_step_id == Some(executed_step_id) =>
            {
                Settlement::Committed(head.committed_at)
            }
            Ok((head, active)) if outcome.is_ok() && head.branch_id == state.head.branch_id
                && active.step_no == step_no && active.state == SubjectStepState::Planned
                && inference_replanned(state, step_no, executed_step_id, active.step_id) =>
                Settlement::Replanned { replacement_step_id: active.step_id },
            Ok((head, _)) if outcome.is_ok() && head.branch_id == state.head.branch_id
                && head.committed_step_no == step_no && let Some(id) = head.committed_step_id
                && inference_replanned(state, step_no, executed_step_id, id) =>
                Settlement::Replanned { replacement_step_id: id },
            Ok(_) => Settlement::Uncommitted,
            Err(error) => {
                state.store.journal_runtime_error(
                    state.agent_id,
                    shenko_store::RuntimeErrorContext {
                        kind: "subject_retry_unconfirmed".into(),
                        source_module: module_path!().into(),
                        message: format!(
                            "subject step {step_no} ended after {attempts} retried attempt(s) over {waited_secs}s, but the persisted head could not be read; whether a successor was produced is unconfirmed. The last cause was: {last_reason}."
                        ),
                        step_no: Some(step_no),
                        task_id: None,
                        extra: serde_json::json!({
                            "step_id": executed_step_id,
                            "attempts": attempts,
                            "waited_secs": waited_secs,
                            "outcome": "unconfirmed",
                            "commit_ref": null,
                            "successor_produced": null,
                            "head_error": error.to_string(),
                        }),
                    },
                );
                return;
            }
        },
    };
    let (kind, message, outcome_kind, commit_ref, successor_produced) = match settlement {
        Settlement::Committed(commit_ref) => (
            "subject_retry_settled",
            format!(
                "subject step {step_no} committed after {attempts} retried attempt(s) over {waited_secs}s; the last cause was: {last_reason}. Its inputs were selected before the first attempt, so newer input may have arrived meanwhile."
            ),
            "committed",
            Some(commit_ref.to_string()),
            Some(true),
        ),
        Settlement::Replanned { replacement_step_id } => {
            info!(
                step_no,
                retired_step_id = %executed_step_id,
                %replacement_step_id,
                attempts,
                waited_secs,
                reason = %last_reason,
                "interrupted subject step retired cleanly into same-step replacement"
            );
            return;
        }
        Settlement::Uncommitted => (
            "subject_retry_uncommitted",
            format!(
                "subject step {step_no} ended without a commit after {attempts} retried attempt(s) over {waited_secs}s; the last cause was: {last_reason}. No successor was produced."
            ),
            "uncommitted",
            None,
            Some(false),
        ),
    };
    state.store.journal_runtime_error(
        state.agent_id,
        shenko_store::RuntimeErrorContext {
            kind: kind.into(),
            source_module: module_path!().into(),
            message,
            step_no: Some(step_no),
            task_id: None,
            extra: serde_json::json!({
                "step_id": executed_step_id,
                "attempts": attempts,
                "waited_secs": waited_secs,
                "outcome": outcome_kind,
                "commit_ref": commit_ref,
                "successor_produced": successor_produced,
            }),
        },
    );
}

/// Project the original error without changing its type or recovery policy.
/// ProtocolError's public Display is deliberately terse; its structured
/// details belong in the existing bounded, redacted runtime-error journal.
/// A secondary retry-state failure is reported separately from that error.
fn journal_subject_loop_error(
    state: &SubjectLoopState,
    error: &ShenkoError,
    retry_state_error: Option<&(&str, ShenkoError)>,
) {
    let (mut message, mut extra) = match error {
        ShenkoError::Protocol(protocol) => {
            let cause = if protocol.code == "BROKER_ADMISSION_REJECTED" {
                protocol.details.get("admission_error").and_then(serde_json::Value::as_str)
            } else {
                None
            };
            let message = match cause {
                Some(cause) => format!("subject loop stopped on error: {error}: {cause}"),
                None => format!("subject loop stopped on error: {error}"),
            };
            (message, serde_json::json!({"error": protocol}))
        }
        _ => (format!("subject loop stopped on error: {error}"), serde_json::json!({})),
    };
    if let Some((reason, secondary)) = retry_state_error {
        let secondary_message = secondary.to_string();
        message.push_str(&format!("; {reason}: "));
        message.push_str(&secondary_message);
        extra["retry_state_error"] = match secondary {
            ShenkoError::Protocol(protocol) => serde_json::json!({
                "message": secondary_message,
                "error": protocol,
            }),
            _ => serde_json::json!({"message": secondary_message}),
        };
    }
    warn!(seq = state.step.step_no, err = %message, "主体恢复阻塞，停止新决定，等待重开和对账");
    state.store.journal_runtime_error(
        state.agent_id,
        shenko_store::RuntimeErrorContext {
            kind: "subject_loop".into(),
            source_module: module_path!().into(),
            message,
            step_no: Some(state.step.step_no),
            task_id: None,
            extra,
        },
    );
}

/// Record lightweight factual trigger provenance for an identity revision:
/// which input channels/sources were selected in the authoring step and any
/// restored revision number. Purely factual metadata; never blocks edits.
fn step_identity_provenance(
    events: &[InboxEvent],
    restored_from_revision: Option<u64>,
) -> IdentityProvenance {
    let mut channels = std::collections::BTreeSet::new();
    let mut event_ids = Vec::with_capacity(events.len());
    for event in events {
        event_ids.push(event.event_id);
        let audience = event
            .payload
            .get("audience")
            .or_else(|| event.payload.get("kind"))
            .and_then(|v| v.as_str());
        match audience {
            Some(aud) if !aud.trim().is_empty() => {
                channels.insert(format!("{}:{}", event.source, aud.trim()));
            }
            _ => {
                channels.insert(event.source.clone());
            }
        }
    }
    if channels.is_empty() {
        channels.insert("idle".to_string());
    }
    IdentityProvenance {
        trigger_channels: channels.into_iter().collect(),
        trigger_event_ids: event_ids,
        restored_from_revision,
    }
}

/// The engineering default: one subject step selects at most this
/// many input events (live wake and durable drain together).
const MAX_STEP_EVENTS: usize = 64;

/// The largest batch a subject's own attention policy may ask for. The bound
/// is the harness's: a policy can narrow the subject's attention, never widen
/// it past what one step can carry.
const MAX_STEP_EVENTS_LIMIT: usize = MAX_STEP_EVENTS * 4;

/// The shortest wait the harness accepts: a step that never waits would spin.
const MIN_IDLE_WAIT_MS: u64 = 1;

/// The longest wait the harness accepts before it hands the turn back.
const MAX_IDLE_WAIT_MS: u64 = 5_000;

/// How the subject wants one step to look: how many inputs it reads, and how
/// long it waits for more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct AttentionBudget {
    pub(super) max_events_per_step: usize,
    pub(super) idle_wait_ms: u64,
}

impl Default for AttentionBudget {
    fn default() -> Self {
        Self {
            max_events_per_step: MAX_STEP_EVENTS,
            idle_wait_ms: 80,
        }
    }
}

/// Role and output contract of the subject. It names the framework, never the
/// instance, and does not vary with identity revisions (R054). The default
/// address is the owner's 2026-12-06 ruling (decision 0013); the shipped
/// `subject.frame` seed carries the same sentence, byte for byte.
pub(crate) const SUBJECT_CONTRACT: &str = "你是一个持续运行的个人 agent，运行在 Shenko 框架上。\n\
     你有持续的内心生活：关注、兴趣、承诺、疑问。\n\
     你在没有外部消息时也继续思考——空闲不是停止的理由。\n\
     思考是连续的，上一步的想法会成为这一步的起点。\n\
     网页直聊直接显示可见正文，外部渠道消息通过本轮提供的发送工具投递。\n\
     需要称呼对方时，默认使用小写的 user。对方明确指定了其他称呼时，使用对方指定的称呼。";

/// System prompt for the continuous subject: contract → persona → per-step
/// suffix. The ordering keeps the stable part first.
/// Stable prefix: role contract, the installed native definitions and the
/// persona. This ordering keeps it first so the model/template binding stays
/// reusable across steps; the context profile digest covers this text, not the
/// per-step suffix.
#[derive(Default)]
pub(super) struct SystemPrompt {
    pub text: String,
    pub sections: Vec<shenko_types::subject::SystemPromptSection>,
}

impl SystemPrompt {
    pub fn finish_section(&mut self, label: &str, source: impl Into<String>) {
        let end_byte = self.text.len();
        if end_byte > self.sections.last().map_or(0, |section| section.end_byte) {
            self.sections.push(shenko_types::subject::SystemPromptSection {
                label: label.into(), source: source.into(), end_byte,
            });
        }
    }
}

pub(super) fn stable_system_prompt(state: &SubjectLoopState) -> SystemPrompt {
    stable_system_prompt_with_frame(state, None, None)
}

/// Render installed constitution chapters for the static prefix of
/// `system_prompt` immediately above `persona_section`.
///
/// Returns `None` when `chapters` is empty so the constitution slot is
/// completely omitted when no constitution unit is installed or enabled
/// (zero hardcoded morality in kernel).
pub fn render_constitution_section(
    chapters: &[ConstitutionChapter],
    mode: ConstitutionProjectionMode,
    max_context_tokens: Option<u32>,
) -> Option<(String, String)> {
    if chapters.is_empty() {
        return None;
    }
    let estimated_full_tokens = chapters
        .iter()
        .map(|chapter| shenko_context_policy::estimate_tokens(&chapter.body).saturating_add(32))
        .fold(0_u32, u32::saturating_add);
    let use_full = match mode {
        ConstitutionProjectionMode::Full => true,
        ConstitutionProjectionMode::Layered => false,
        ConstitutionProjectionMode::Auto => match max_context_tokens {
            None => true,
            Some(window) if window < 32_768 => false,
            Some(window) => estimated_full_tokens <= window / 3,
        },
    };
    let mut text = String::new();
    if use_full {
        text.push_str("## 已安装的宪法\n");
        for chapter in chapters {
            text.push_str(&format!(
                "\n### {}（{}@{}）\n{}\n",
                chapter.title,
                chapter.unit_id,
                chapter.revision,
                chapter.body.trim(),
            ));
        }
        let source = format!(
            "cap.subject-constitution · full ({} chapters)",
            chapters.len()
        );
        Some((source, text.trim_end().to_owned()))
    } else {
        text.push_str("## 已安装的宪法（分层投影：核心章节全文 + 完整章节索引）\n");
        let has_pinned = chapters.iter().any(|chapter| chapter.pinned);
        for (idx, chapter) in chapters.iter().enumerate() {
            if chapter.pinned || (!has_pinned && idx == 0) {
                text.push_str(&format!(
                    "\n### {}（{}@{}）\n{}\n",
                    chapter.title,
                    chapter.unit_id,
                    chapter.revision,
                    chapter.body.trim(),
                ));
            }
        }
        text.push_str(
            "\n### 完整宪法章节索引（按需使用 cognition.unit.read 读取各章全文）\n",
        );
        for chapter in chapters {
            let marker = if chapter.pinned { " [已展开]" } else { "" };
            text.push_str(&format!(
                "- {}（{}@{}）{}：{}\n",
                chapter.title,
                chapter.unit_id,
                chapter.revision,
                marker,
                chapter.capability_card.trim(),
            ));
        }
        let source = format!(
            "cap.subject-constitution · layered ({} chapters)",
            chapters.len()
        );
        Some((source, text.trim_end().to_owned()))
    }
}

/// The stable prefix with the subject's own role frame and optional installed
/// constitution slot. Exact section order:
/// 1. `主体角色` (`SUBJECT_CONTRACT` / `cap.subject-frame`)
/// 2. `正文与工具` (`native_output::CONTRACT`)
/// 3. `[OPTIONAL] 已安装的宪法` (omitted when no constitution unit is enabled)
/// 4. `身份` (`persona_section`: `name` / `soul` / `personality`)
pub(super) fn stable_system_prompt_with_frame(
    state: &SubjectLoopState,
    frame_decision: Option<&CapabilityDecision>,
    constitution_decision: Option<&ConstitutionDecision>,
) -> SystemPrompt {
    let (source, frame) = state.subject_frame_with(frame_decision).unwrap_or_else(||
        ("shenko-subject · SUBJECT_CONTRACT".into(), SUBJECT_CONTRACT.into()));
    let mut prompt = SystemPrompt { text: frame, sections: Vec::new() };
    prompt.finish_section("主体角色", source);
    prompt.text.push_str("\n\n");
    prompt.text.push_str(crate::native_output::CONTRACT);
    prompt.finish_section("正文与工具", "shenko-subject · native_output");
    if let Some(ConstitutionDecision::Installed { chapters }) = constitution_decision {
        let mode = state.effective_constitution_mode();
        let max_context = state
            .context_model_capabilities()
            .as_ref()
            .and_then(|caps| caps.max_context_tokens);
        if let Some((constitution_source, rendered)) =
            render_constitution_section(chapters, mode, max_context)
        {
            prompt.text.push_str("\n\n");
            prompt.text.push_str(&rendered);
            prompt.finish_section("已安装的宪法", constitution_source);
        }
    }
    if let Some(identity) = &state.identity {
        prompt.text.push_str("\n\n");
        prompt.text.push_str(&state.identity_service.persona_section(identity));
        prompt.finish_section("身份", format!("{} · revision {}", state.identity_service.revision(), identity.revision));
    }
    prompt
}

/// 恢复分支第一步的提示。父步骤的选择被继承，但模型结果没有提交；
/// 回复只在提交后发出。行为验收调用同一个 formatter。
pub fn recovery_branch_notice(reason: &str, parent_step_no: u64, inherited_inputs: usize) -> String {
    format!(
        "\n\n[刚切到恢复分支] 系统把你切到了这条新分支，原因：{}。上一条分支的第 {} 步没能存下来，那次写的内容没生效，也没往外发消息。那一轮看到的 {} 条消息已经原样带过来了，你可能有印象。更早之前的对话和记录都还在，想核对可以用 history.query 查。\n",
        reason,
        parent_step_no,
        inherited_inputs,
    )
}

/// Whether the step's actual offered tools include `context.notebook`.
pub(super) fn has_notebook_tool(offered_tools: &[shenko_types::tool::OfferedTool]) -> bool {
    offered_tools.iter().any(|tool| {
        matches!(
            &tool.executor,
            shenko_types::tool::ToolExecutor::Native { kind, .. }
                if kind == "context.notebook"
        )
    })
}

/// Step-offered capability flags that gate per-step tool status prompts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct OfferedStepTools {
    pub(super) semantic_wait: bool,
    pub(super) notebook: bool,
}

impl OfferedStepTools {
    pub(super) fn from_offered(offered_tools: &[shenko_types::tool::OfferedTool]) -> Self {
        Self {
            semantic_wait: offered_tools.iter().any(|tool| tool.name == "semantic_wait"),
            notebook: has_notebook_tool(offered_tools),
        }
    }
}

/// Per-step material: retrieved awareness, rolling goals, identity receipt and
/// the semantic-wait notice. It follows the stable prefix and does not by
/// itself invalidate the context window.
pub(super) fn append_step_context(
    state: &SubjectLoopState,
    awareness: &[String],
    obligations: &[PendingObligation],
    offered: OfferedStepTools,
    prompt: &mut SystemPrompt,
) {

    if !awareness.is_empty() {
        prompt.text.push_str(
            "\n\n手边装着的参考卡片（给你提个醒、换个角度看，不是命令；此刻用不用、怎么改，全由你定。想看完整内容时，拿卡片上的 unit_id 和 revision 用 cognition.unit.read 读，不会自动塞进上下文）：\n",
        );
        for (index, body) in awareness.iter().enumerate() {
            prompt.text.push_str(&(index + 1).to_string());
            prompt.text.push_str(". ");
            prompt.text.push_str(body.trim());
            prompt.text.push('\n');
        }
    }

    // A recovery fork moves the subject onto a new branch and hands it the
    // parent's uncommitted selection. Without this the same inputs simply
    // appear again, as if nothing had happened.
    if state.step.step_no == 1 && state.head.branch_origin.is_some() {
        match state.store.subject_branch_fork(state.head.branch_id.clone()) {
            Ok(Some(fork)) => prompt.text.push_str(&recovery_branch_notice(
                &fork.reason,
                fork.parent_head.committed_step_no + 1,
                fork.inherited_inputs.len(),
            )),
            Ok(None) => {}
            Err(error) => prompt.text.push_str(&format!(
                "\n\n[刚切到恢复分支] 你刚切到一条恢复分支的第一步，但没读到切分记录（{error}），还不清楚原因和带过来的消息有哪些。\n"
            )),
        }
    }
    prompt.finish_section("认知目录", "CognitionCatalog · disclosure_at");

    if !obligations.is_empty() {
        prompt.text.push_str("\n\n你记下来还没做完的事（做完了或决定不做了，记得调用工具说清结果和原因）：\n");
        prompt.text.push_str(&serde_json::to_string(obligations).expect("obligation projection serializes"));
        prompt.text.push(char::from(10));
    }

    prompt.finish_section("未完待办", "Store · pending obligations");

    // The capabilities this installation cannot serve yet. The subject asked
    // for them, so the gap is a fact it must be able to see — it can install
    // the capability or carry the intent forward (G57).
    let unbound = state
        .store
        .unbound_subject_intents(state.agent_id, 8)
        .unwrap_or_default();
    if !unbound.is_empty() {
        prompt.text.push_str(
            "\n\n你之前提过、但这台机器还没装对应工具的请求（这台机器没执行过，有没有产生外部影响还不确定；装好工具后再提，或者换个做法都行）：\n",
        );
        for intent in &unbound {
            prompt.text.push_str(&format!(
                "- [intent {}] {} / {}：{}\n",
                intent.intent_id,
                intent.kind,
                intent.contract,
                intent.result_ref.as_deref().unwrap_or("capability not installed")
            ));
        }
    }

    prompt.finish_section("未绑定意图", "Store · unbound_subject_intents");

    // #248: separate three distinct blocked facts on the current branch:
    // unbound/missing capability (above), pre-dispatch validation or stale
    // revision rejection (installed tool refused before any external write),
    // and dispatched refusal (broker/executor attempted and refused).
    let pre_dispatch_refused = state
        .store
        .pre_dispatch_refused_subject_intents(state.agent_id, &state.head.branch_id, 8)
        .unwrap_or_default();
    if !pre_dispatch_refused.is_empty() {
        prompt.text.push_str(
            "\n\n先前提出过、对应工具在动手前校验未通过的请求（工具已装好，没有提交实际修改；请先核对最新版本号或参数再决定是否重提）：\n",
        );
        for intent in &pre_dispatch_refused {
            prompt.text.push_str(&format!(
                "- [intent {}] {} / {}：{}\n",
                intent.intent_id,
                intent.kind,
                intent.contract,
                intent
                    .result_ref
                    .as_deref()
                    .unwrap_or("派发前校验未通过，未记录具体原因")
            ));
        }
    }

    prompt.finish_section(
        "派发前未通过",
        "Store · pre_dispatch_refused_subject_intents",
    );

    let attempted = state
        .store
        .attempted_but_blocked_subject_intents(state.agent_id, &state.head.branch_id, 8)
        .unwrap_or_default();
    if !attempted.is_empty() {
        prompt.text.push_str(
            "\n\n先前已经派发给执行器、但没能生效的请求（附当时记录的具体原因）：\n",
        );
        for intent in &attempted {
            prompt.text.push_str(&format!(
                "- [intent {}] {} / {}：{}\n",
                intent.intent_id,
                intent.kind,
                intent.contract,
                intent
                    .result_ref
                    .as_deref()
                    .unwrap_or("已派发，但未记下具体原因")
            ));
        }
    }

    prompt.finish_section(
        "已派发未生效",
        "Store · attempted_but_blocked_subject_intents",
    );

    if let Some(snapshot) = state.broker.as_ref().map(|broker| broker.kv_allocation_snapshot())
        .filter(|snapshot| snapshot.applicable)
    {
        prompt.text.push_str("\n\n当前的推理资源分配倾向（这里的权重只是相对倾向，不是死比例或硬上限）：\n");
        prompt.text.push_str(&format!(
            "revision={} domain={} subject_rebuild_weight={} children_rebuild_weight={} applicable={}\n",
            snapshot.revision,
            snapshot.domain.domain_id,
            snapshot.preferences.subject_rebuild_weight,
            snapshot.preferences.children_rebuild_weight,
            snapshot.applicable
        ));
    }

    prompt.finish_section("KV 分配偏好", "Broker · kv_allocation_snapshot");

    let policy_receipts = state
        .store
        .settled_resource_policy_receipts(&state.head.branch_id, 8)
        .unwrap_or_default();
    if !policy_receipts.is_empty() {
        prompt.text.push_str("\n\n刚生效的资源调整：\n");
        for (intent_id, result) in policy_receipts {
            prompt.text.push_str(&format!(
                "- {}：{}\n",
                intent_id,
                result.as_deref().unwrap_or("settled")
            ));
        }
    }
    prompt.finish_section("资源调整反馈", "Store · settled_resource_policy_receipts");

    let task_cancel_receipts = state.store.projected_task_cancellations(&state.head, 8).unwrap_or_default();
    if !task_cancel_receipts.is_empty() {
        prompt.text.push_str("\n\n取消后台任务的进展（settled 表示已收下取消请求，blocked 表示没执行）：\n");
        for (id, status, result) in task_cancel_receipts {
            prompt.text.push_str(&format!("- {id} / {status}：{}\n", result.as_deref().unwrap_or("pending")));
        }
    }

    if !state.goals.is_empty() {
        prompt.text.push_str("\n\n当前关注的方向：\n");
        for g in &state.goals {
            prompt.text.push_str(&format!("- {g}\n"));
        }
    }

    prompt.finish_section("关注方向", "SubjectLoopState · goals");

    if let Some(receipt) = &state.identity_receipt {
        if matches!(receipt.outcome, IdentityOutcome::Conflict { .. }) {
            prompt.text.push_str(
                "\n上一轮改身份没生效：在你刚才思考的这会儿，身份信息刚被人改过，请看现在的最新内容再决定。详情：",
            );
            prompt.text.push_str(&serde_json::to_string(receipt).expect("identity receipt serializes"));
        }
    }
    prompt.finish_section("身份变动反馈", "Store · identity_receipt");

    if offered.semantic_wait {
        let is_quiet = state
            .semantic_wait
            .as_ref()
            .is_some_and(|wait| wait.is_active() && state.quiet_wait == Some(wait.wait_id));
        prompt.text.push_str(&crate::own_time::wait_status_line(
            state.semantic_wait.as_ref(),
            is_quiet,
            chrono::Utc::now(),
        ));
    }
    prompt.finish_section("语义等待", "Store · semantic_wait");

    if offered.semantic_wait
        && let Some(receipt) = &state.semantic_wait_receipt
        && let SemanticWaitOutcome::Rejected { reason } = &receipt.outcome
    {
        prompt.text.push_str("\n上一轮 semantic_wait 未生效：");
        prompt.text.push_str(&crate::own_time::summarize_wait_condition(reason, 200));
        prompt.text.push('\n');
    }

    prompt.finish_section("留意变动反馈", "Store · semantic_wait_receipt");

    if !state.last_step_tool_errors.is_empty() {
        prompt.text.push_str("\n\n[上一轮有工具调用被拒]");
        if state.last_step_quiet_withheld {
            prompt.text.push_str(
                " 上一轮虽然请求或保持静默等待，但因同轮存在被拒的工具调用，系统没有进入长静默，而是及时唤醒了这一轮以便你核对补救（原等待截止时间不变）：\n",
            );
        } else {
            prompt.text.push_str(
                " 上一轮以下工具调用未通过校验、没有生效，请核对是否需要修正并重新调用：\n",
            );
        }
        for err in &state.last_step_tool_errors {
            prompt.text.push_str(&format!(
                "- 第 {} 步 `{}` 被拒：{}\n",
                err.step_no, err.tool_name, err.reason
            ));
        }
    }
    prompt.finish_section("工具拒收反馈", "SubjectLoopState · last_step_tool_errors");

    let notebook_status = if offered.notebook {
        shenko_context_policy::NotesJournal::head(
            &shenko_context_policy::StoreNotesJournal::new(
                Arc::clone(&state.store),
                EntityId(state.head.branch_id.0),
            ),
        )
        .ok()
        .map(|head| shenko_context_policy::NotebookStatusSnapshot::from_head(head.as_ref()))
    } else {
        None
    };

    // Keep the live branch notebook revision and byte usage in the per-step
    // dynamic tail (never mutating the sealed window prefix) only when this
    // step actually offers `context.notebook`, a note already exists on this
    // branch, and no rollover reminder is already carrying the same status line.
    if offered.notebook
        && state.pending_reminder.is_none()
        && let Some(status) = notebook_status.as_ref().filter(|status| status.revision > 0)
    {
        prompt.text.push_str("\n\n[工作笔记状态] ");
        prompt
            .text
            .push_str(&shenko_context_policy::format_notebook_status_line(status));
        prompt.text.push('\n');
    }
    prompt.finish_section("工作笔记状态", "shenko-context-policy · StoreNotesJournal");

    // Once per committed window, when the observed pressure crosses the
    // installed notes strategy's own threshold. This is a capability
    // reminder, not a required procedure: it never cuts a window by itself.
    // It is the reminder the S0 projection read for THIS request, so the
    // prompt and the answer recorded at commit name the same fact.
    if offered.notebook && state.pending_reminder.is_some() {
        prompt.text.push_str("\n\n");
        prompt
            .text
            .push_str(&shenko_context_policy::format_rollover_reminder(
                notebook_status.as_ref(),
            ));
        prompt.text.push('\n');
    }
    prompt.finish_section("上下文提醒", "shenko-context-policy · ROLLOVER_REMINDER");

    if !state.reconciliation_docket.is_empty() {
        // These are durable facts about effects nobody has proven either way.
        // They are not a queue and not a suggestion: the subject may accept
        // one, or leave it open.
        prompt.text.push_str(
            "\n\n下面这些事发出去后断了信，还不确定有没有做成（不算成功，也不算失败，系统也不会自己重发）：\n",
        );
        for entry in &state.reconciliation_docket {
            let mut view = serde_json::json!({
                "case_id": entry.case.case_id,
                "operation": entry.operation_name,
                "operation_state": entry.operation_state,
                "effect_status": entry.effect_status,
                "reason": entry.case.reason,
                "evidence_refs": entry.case.evidence_refs,
            });
            if let Some(diagnostic) = &entry.diagnostic
                && let Ok(value) = serde_json::to_value(diagnostic)
            {
                view["diagnostic"] = value;
            }
            prompt.text.push_str("- ");
            prompt.text.push_str(&serde_json::to_string(&view).expect("docket view serializes"));
            prompt.text.push('\n');
        }
        prompt.text.push_str(
            "如果你觉得可以先带着这份不确定去做别的事，可以调用 reconcile，传入 {\"case_id\":\"上面某个 case_id\",\"reason_refs\":[\"该 case 的 evidence_refs 之一\"],\"remaining_impact\":\"还差什么没确认、会有什么影响\"} 记下你的判断。这不会把结果改成成功，也不会重发；后面拿到确切消息时系统会再更新。\n",
        );
    }

    prompt.finish_section("还没确认结果的事", "Store · reconciliation_docket");
}

#[cfg(test)]
pub(super) fn build_system_prompt(
    state: &SubjectLoopState,
    awareness: &[String],
    obligations: &[PendingObligation],
) -> String {
    build_system_prompt_with_tools(state, awareness, obligations, true)
}

#[cfg(test)]
pub(super) fn build_system_prompt_with_tools(
    state: &SubjectLoopState,
    awareness: &[String],
    obligations: &[PendingObligation],
    semantic_wait_offered: bool,
) -> String {
    let mut prompt = stable_system_prompt(state);
    let notebook = crate::native_output::catalog(state)
        .map(|tools| has_notebook_tool(&tools))
        .unwrap_or(false);
    append_step_context(
        state,
        awareness,
        obligations,
        OfferedStepTools {
            semantic_wait: semantic_wait_offered,
            notebook,
        },
        &mut prompt,
    );
    prompt.text
}

#[derive(Default)]
struct AnthropicRawInputUsage {
    input_tokens: Option<u64>,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
}

impl AnthropicRawInputUsage {
    fn merge(&mut self, reported: Self) {
        self.input_tokens = reported.input_tokens.or(self.input_tokens);
        self.cache_read_tokens = reported.cache_read_tokens.or(self.cache_read_tokens);
        self.cache_write_tokens = reported.cache_write_tokens.or(self.cache_write_tokens);
    }
}

fn optional_usage_u64(usage: &serde_json::Value, key: &str) -> Option<Option<u64>> {
    match usage.get(key) {
        None | Some(serde_json::Value::Null) => Some(None),
        Some(value) => value.as_u64().map(Some),
    }
}

fn extract_anthropic_frame_usage(
    value: &serde_json::Value,
    profile: Option<&shenko_broker::profile::ProviderProfile>,
    allow_blocking: bool,
) -> Option<AnthropicRawInputUsage> {
    let scope = match value.get("type").and_then(serde_json::Value::as_str) {
        Some("message_start") => value.get("message")?,
        Some("message_delta") => value,
        Some("message") if allow_blocking => value,
        Some(_) => return None,
        None => {
            if value
                .pointer("/message/usage")
                .is_some_and(serde_json::Value::is_object)
            {
                value.get("message")?
            } else if allow_blocking || value.get("usage").is_some_and(serde_json::Value::is_object)
            {
                value
            } else {
                return None;
            }
        }
    };
    if let Some(profile) = profile {
        let mapped = profile.read_usage(scope);
        let input_tokens = if profile.usage.input_tokens_path.is_some() {
            mapped.input_tokens
        } else {
            scope
                .pointer("/usage/input_tokens")
                .and_then(serde_json::Value::as_u64)
        };
        let cache_read_tokens = if profile.usage.cache_read_tokens_path.is_some() {
            mapped.cache_read_tokens
        } else {
            None
        };
        let cache_write_tokens = if profile.usage.cache_write_tokens_path.is_some() {
            mapped.cache_write_tokens
        } else {
            None
        };
        Some(AnthropicRawInputUsage {
            input_tokens,
            cache_read_tokens,
            cache_write_tokens,
        })
    } else {
        let usage = scope.get("usage").filter(|v| v.is_object())?;
        Some(AnthropicRawInputUsage {
            input_tokens: usage.get("input_tokens").and_then(serde_json::Value::as_u64),
            cache_read_tokens: usage
                .get("cache_read_input_tokens")
                .and_then(serde_json::Value::as_u64),
            cache_write_tokens: usage
                .get("cache_creation_input_tokens")
                .and_then(serde_json::Value::as_u64),
        })
    }
}

fn anthropic_observed_input_tokens(
    outcome: &shenko_types::subject::SubjectModelOutcome,
    profile: Option<&shenko_broker::profile::ProviderProfile>,
) -> Option<u32> {
    let usage = outcome.usage.as_ref()?;
    let normalized_input = usage.get("input_tokens")?.as_u64()?;
    let normalized_cache_read = optional_usage_u64(usage, "cache_read_tokens")?;
    let normalized_cache_write = optional_usage_u64(usage, "cache_write_tokens")?;

    // Mirror the broker's blocking and streaming Anthropic Messages parsing
    // (`parse_anthropic_messages_response`, `parse_anthropic_messages_frame`
    // and `StreamAccumulator::push_frame` / `merge_usage`): single JSON reads
    // `usage`, while streamed multi-frame raw responses merge `message_start`
    // (`/message/usage`) and `message_delta` (`/usage`) in stream order.
    let merged = if let Ok(value) = serde_json::from_str::<serde_json::Value>(&outcome.raw_response)
    {
        extract_anthropic_frame_usage(&value, profile, true)?
    } else {
        let mut acc = AnthropicRawInputUsage::default();
        let mut saw_usage_frame = false;
        for frame in shenko_types::subject::raw_response_frames(&outcome.raw_response) {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(frame) else {
                continue;
            };
            if let Some(reported) = extract_anthropic_frame_usage(&value, profile, false) {
                saw_usage_frame = true;
                acc.merge(reported);
            }
        }
        if !saw_usage_frame {
            return None;
        }
        acc
    };

    if merged.input_tokens != Some(normalized_input)
        || merged.cache_read_tokens != normalized_cache_read
        || merged.cache_write_tokens != normalized_cache_write
    {
        return None;
    }

    // Anthropic Messages reports `cache_read_input_tokens` and
    // `cache_creation_input_tokens` separately from `input_tokens`; total
    // context input is their exact substantiated sum.
    let total = normalized_input
        .checked_add(normalized_cache_read.unwrap_or(0))?
        .checked_add(normalized_cache_write.unwrap_or(0))?;
    u32::try_from(total).ok()
}

fn observed_input_tokens(
    outcome: &shenko_types::subject::SubjectModelOutcome,
    binding: Option<&shenko_broker::request::ProviderBinding>,
) -> Option<u32> {
    use shenko_broker::request::ProviderBinding;

    #[derive(serde::Deserialize)]
    struct Response<T> { usage: Option<T> }
    #[derive(serde::Deserialize)]
    struct LocalUsage { prompt_tokens: Option<u64> }

    let binding = binding?;
    match binding {
        ProviderBinding::Anthropic { .. } => {
            return anthropic_observed_input_tokens(outcome, None);
        }
        ProviderBinding::Profile { profile, .. }
            if profile.api_protocol() == shenko_broker::compat::ApiProtocol::AnthropicMessages =>
        {
            return anthropic_observed_input_tokens(outcome, Some(profile));
        }
        ProviderBinding::Stub { .. } => return None,
        ProviderBinding::Local { .. } | ProviderBinding::Profile { .. } => {}
    }

    let normalized = outcome.usage.as_ref()?.get("input_tokens")?.as_u64()?;
    // Older normalized outcomes may contain a fabricated zero. Only the raw
    // field selected by the sealed S0 provider binding can substantiate it.
    let raw = match binding {
        ProviderBinding::Local { .. } => {
            let prompt_tokens = |json: &str| {
                serde_json::from_str::<Response<LocalUsage>>(json).ok()?.usage?.prompt_tokens
            };
            prompt_tokens(&outcome.raw_response).or_else(|| {
                shenko_types::subject::raw_response_frames(&outcome.raw_response)
                    .rev().find_map(prompt_tokens)
            })?
        }
        ProviderBinding::Profile { profile, .. } => {
            // Mirror the broker's per-frame normalization
            // (parse_openai_completions_usage): the frame-level usage object
            // first, then a per-choice usage object, otherwise the mapping
            // still applies to the frame itself. An unmapped counter falls
            // back to the standard prompt_tokens field of a present usage
            // object, exactly like the broker. The merged receipt keeps the
            // last frame that reported, so the frame scan runs in reverse.
            // A shape neither path can read stays unknown.
            let count = |json: &str| {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
                    return None;
                };
                let choice = value
                    .get("choices")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|choices| choices.first());
                let scope = if value.get("usage").is_some_and(serde_json::Value::is_object) {
                    Some(&value)
                } else {
                    choice.filter(|choice| choice.get("usage").is_some_and(serde_json::Value::is_object))
                };
                let mapped = scope
                    .map(|scope| profile.read_usage(scope).input_tokens)
                    .unwrap_or_else(|| profile.read_usage(&value).input_tokens);
                if mapped.is_some() || profile.usage.input_tokens_path.is_some() {
                    return mapped;
                }
                // The broker's unmapped-counter fallback: the standard
                // prompt_tokens field of whichever usage object is present.
                let usage_obj = value
                    .get("usage")
                    .filter(|v| v.is_object())
                    .or_else(|| choice.and_then(|c| c.get("usage")).filter(|v| v.is_object()));
                usage_obj?.get("prompt_tokens").and_then(serde_json::Value::as_u64)
            };
            count(&outcome.raw_response).or_else(|| {
                shenko_types::subject::raw_response_frames(&outcome.raw_response).rev().find_map(count)
            })?
        }
        ProviderBinding::Anthropic { .. } | ProviderBinding::Stub { .. } => unreachable!(),
    };
    if raw != normalized { return None; }
    u32::try_from(raw).ok()
}

#[derive(Default)]
struct PreviousProjection {
    binding: Option<shenko_broker::request::ProviderBinding>,
    estimated: Option<u32>,
    window: Option<EntityId>,
}

fn sealed_previous_projection(
    store: &shenko_store::store::Store,
    step: &SubjectStep,
) -> Result<PreviousProjection, ShenkoError> {
    let Some(object) = &step.input_plan_ref else { return Ok(PreviousProjection::default()) };
    let input: serde_json::Value = serde_json::from_slice(&read_sealed(store, object)?)?;
    if !matches!(
        input.get("schema_version").and_then(serde_json::Value::as_u64),
        Some(12..=20)
    ) {
        // Older committed history can still be read, but its prior usage is
        // not silently bound to this new projection.
        return Ok(PreviousProjection::default());
    }
    let binding = input.get("provider_binding").cloned()
        .ok_or_else(|| ShenkoError::conflict("sealed provider binding missing"))
        .and_then(|value| Ok(serde_json::from_value(value)?))?;
    let estimated = match input.pointer("/context/estimated_input_tokens").and_then(serde_json::Value::as_u64) {
        Some(value) => Some(u32::try_from(value).map_err(|_| ShenkoError::conflict("sealed estimate overflow"))?),
        None => {
            let payload = input.get("payload").cloned()
                .ok_or_else(|| ShenkoError::conflict("sealed request payload missing"))?;
            estimate_payload_tokens(&serde_json::from_value(payload)?, 0)
        }
    };
    let window = input.pointer("/context/source/window_id").cloned().map(serde_json::from_value).transpose()?;
    Ok(PreviousProjection { binding, estimated, window })
}


/// From this plan schema on, a plan names its pictures as objects.
const NAMED_PICTURES_SCHEMA: u32 = 19;

/// Seal the plan of one step. A plan that replaces an older one keeps the
/// schema of the older one, and with it the way its pictures are written.
fn seal_input(
    store: &shenko_store::store::Store, seq: u64, input: &mut FrozenStepInput,
) -> Result<ObjectRef, ShenkoError> {
    if input.schema_version >= NAMED_PICTURES_SCHEMA {
        for (media_type, pictures) in input.payload.messages.iter_mut().flat_map(|message| &mut message.parts)
            .filter_map(shenko_broker::request::InferencePart::pictures_mut)
        {
            for picture in pictures.iter_mut().filter(|picture| picture.object().is_none()) {
                let object = seal_step_object(store, seq, picture, media_type, "input_pictures", "raw", 1)?;
                picture.name(object);
            }
        }
    }
    seal_step_object(store, seq, &serde_json::to_vec(input)?, "application/json",
        "input_plans", "subject_step_input", input.schema_version)
}

/// CAS 失败直接返回，绝不制造空 locator 后继续提交。
fn seal_step_object(
    store: &shenko_store::store::Store,
    _seq: u64,
    data: &[u8],
    media_type: &str,
    namespace: &str,
    codec_name: &str,
    codec_major: u32,
) -> Result<ObjectRef, ShenkoError> {
    Ok(store
        .cas
        .seal_object(data, media_type, namespace, codec_name, codec_major)?
        .object)
}

/// 冷盘上的同步提交可能比观测续期窗口更久。保留原线程和调用栈，
/// 让多线程运行时把定时器和其他任务交给替补 worker。
fn blocking_subject_write<T>(write: impl FnOnce() -> T) -> T {
    if tokio::runtime::Handle::try_current()
        .is_ok_and(|handle| handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
    {
        tokio::task::block_in_place(write)
    } else {
        write()
    }
}

/// How many times the same S1 commit is re-planned after the Store reported
/// its bounded seal attempts were exhausted by a moving snapshot, and the
/// backoff schedule between those attempts. A writer that took the planned
/// commit number or moved a row the plan froze, inside the seal window, is a
/// transient fact: the durable step, its sealed result and its sealed decision
/// are unchanged, so every retry re-plans the identical action and S1 commits
/// at most once.
const S1_SNAPSHOT_RETRY_LIMIT: u32 = 6;
const S1_SNAPSHOT_RETRY_FIRST_BACKOFF: std::time::Duration = std::time::Duration::from_millis(500);
const S1_SNAPSHOT_RETRY_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_secs(8);

/// Retry one S1 commit across the transient seal-window conflict.
///
/// The step is already durable ResultRecorded when this runs: the retry
/// never re-infers, never seals a different decision and never invents a
/// successor. Each attempt revalidates head, step and authority against
/// durable state, so a conflict that is not the transient one (or a moved
/// head) surfaces exactly as before and the loop still stops for
/// reconciliation. `Ok(None)` means cancellation arrived during the backoff;
/// the durable step stays uncommitted for the next runtime incarnation.
async fn commit_s1_snapshot_retry<R>(
    commit: &impl Fn(&SubjectStep) -> Result<R, ShenkoError>,
    step: &SubjectStep,
    seq: u64,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<R>, ShenkoError> {
    let mut attempt = 1;
    let mut backoff = S1_SNAPSHOT_RETRY_FIRST_BACKOFF;
    loop {
        match commit(step) {
            Ok(value) => {
                if attempt > 1 {
                    info!(seq, attempts = attempt, "S1 committed after retrying the transient snapshot conflict");
                }
                return Ok(Some(value));
            }
            Err(error) if attempt < S1_SNAPSHOT_RETRY_LIMIT
                && shenko_store::is_s1_snapshot_conflict(&error) =>
            {
                warn!(seq, attempt, %error, "S1 seal window saw the snapshot move; retrying the same sealed step");
                attempt += 1;
                tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    _ = tokio::time::sleep(backoff) => {}
                }
                backoff = (backoff * 2).min(S1_SNAPSHOT_RETRY_MAX_BACKOFF);
            }
            Err(error) => return Err(error),
        }
    }
}

/// Execute one subject step: S0 (Planned→Preparing) → AwaitingModel → S1 (Committed).
/// Returns the commit ref if S1 succeeded.
async fn execute_step_with_hooks(
    seq: u64,
    events: &[InboxEvent],
    state: &mut SubjectLoopState,
    cancel: &tokio_util::sync::CancellationToken,
    hooks_ref: Option<&HookSnapshot>,
) -> Result<Option<CommitRef>, ShenkoError> {
    state.subject_stop = cancel.clone();
    // The whole step is one reported phase. A step that returned without
    // sealing an S0 was indistinguishable from a step that did nothing; this
    // bound is what makes "the subject spent five minutes and never dispatched"
    // visible.
    use shenko_store::timing::{Binding, Phase, Span};
    let binding = Binding {
        subject_id: Some(state.agent_id),
        operation_id: Some(state.step.step_id),
        ..Default::default()
    };
    let _step = Span::bound("subject.step", binding);
    let start = Phase::bound("subject.step_start", binding);
    state.refresh_contributions()?;
    let store = Arc::clone(&state.store);
    // Pin one graph through all phases of this invocation. A hot swap must not
    // combine an old BeforeInference with a new AfterInference handler set.
    // The registry comes from the plugin runtime when it publishes one; an
    // absent runtime is a typed refusal at S0, never a silently empty graph.
    let step_id = state.step.step_id;
    let next_step_id = EntityId::new();
    let mut step = state.step.clone();
    if step.step_no != seq {
        return Err(ShenkoError::conflict(
            "step is not the registered successor",
        ));
    }
    let resumed_input = validate_resume(&store, &step)?;
    drop(start);
    let mut input = if step.state == SubjectStepState::Planned {
        let identity = Phase::bound("subject.identity_and_hooks", binding);
        let identity_service = state
            .plugin_context
            .try_service::<IdentityService>()
            .map_err(|e| ShenkoError::other(format!("IDENTITY_PROVIDER_UNAVAILABLE: {e}")))?;
        state.identity_service = identity_service;
        state.identity = store.latest_identity(state.agent_id)?;
        // The hook graph this step dispatches under is sealed together with
        // the request. An absent hook runtime is a typed refusal: an empty
        // graph would pretend that hooks ran.
        let hook_graph_ref = seal_hook_graph(&store, seq, hooks_ref)?;
        // The provider selection is resolved BEFORE the seal: the request
        // states the exact account/profile/model it will use, and the
        // dispatch resolves this exact installed binding, so a post-seal
        // replacement transport is refused instead of applied.
        // Observe expiry before routing; a restart never renews the deadline.
        // Active waits retain their durable original model, while an ended or
        // expired wait lets the next S0 use the current routing policy.
        state.semantic_wait = store.observe_semantic_wait(&state.head)?;
        drop(identity);
        let routing = Span::bound("subject.route", binding);
        let route = if let Some(wait) = state.semantic_wait.as_ref().filter(|wait| wait.is_active()) {
            let mut route = semantic_wait_route(&store, state.broker.as_ref(), wait)?;
            let remaining = (wait.deadline_at - chrono::Utc::now()).to_std().unwrap_or_default();
            let planned = {
                let expiry = tokio::time::sleep(remaining);
                let quota = select_quota_route(
                    &store, route.broker.as_ref().or(state.broker.as_ref()), cancel,
                    &state.quota_strategies, QuotaRouteOwner::Subject { agent: state.agent_id, allow_rebind: false },
                );
                futures::pin_mut!(expiry, quota);
                // Poll expiry first so a ready quota decision cannot extend the wait.
                match select(expiry, quota).await {
                    Either::Left(_) => None,
                    Either::Right((planned, _)) => planned?,
                }
            };
            let Some(planned) = planned else { return Ok(None) };
            route.selection = planned.selection;
            route
        } else {
            let Some(route) = select_quota_route(
                &store, state.broker.as_ref(), cancel, &state.quota_strategies,
                QuotaRouteOwner::Subject { agent: state.agent_id, allow_rebind: true },
            ).await? else {
                return Ok(None);
            };
            route
        };
        let effort = route.selection.as_ref()
            .and_then(|selection| selection.effort.as_ref().map(|effort| effort.native));
        let max_tokens = route.selection.as_ref().map_or(state.max_tokens,
            |selection| selection.output_budget_opt(state.max_tokens));
        let selected = route.broker.or_else(|| {
            state.broker.as_ref().filter(|_| effort.is_some() || max_tokens != state.max_tokens).cloned()
        });
        if let Some(selected) = selected {
            let capabilities = if let Some(model) = &state.prepared_model
                && model.broker.binding() == selected.binding()
            {
                model.capabilities.clone()
            } else if state.model_capabilities.as_ref()
                .is_some_and(|caps| &caps.binding == selected.binding())
            {
                state.model_capabilities.clone()
            } else {
                let probe = tokio::select! {
                    _ = cancel.cancelled() => return Ok(None),
                    _probe = selected.probe_binding(shenko_broker::ProbeScope::Full) => _probe.map_err(|error|
                        ShenkoError::conflict(format!("selected model metadata failed: {error:#}")))?,
                };
                if probe.binding != *selected.binding()
                    || probe.usability != shenko_broker::health::BindingUsability::Available
                {
                    return Err(ShenkoError::conflict(format!(
                        "selected model capabilities are not established: {}", probe.reason,
                    )));
                }
                Some(Arc::new(probe.capabilities.ok_or_else(||
                    ShenkoError::conflict("selected model metadata omitted its exact capabilities"))?))
            };
            state.prepared_model = Some(PreparedSubjectModel { broker: selected, capabilities, effort, max_tokens });
        } else {
            // A configured wait binding or absent policy keeps this path. A
            // previously selected model is not an implicit new default.
            state.prepared_model = None;
        }
        let input_binding = state.context_binding().cloned();
        let child_provider_bindings = state.broker.as_ref()
            .map(|broker| broker.installed_bindings()).unwrap_or_default();
        crate::model_child::validate_child_provider_bindings(&child_provider_bindings)
            .map_err(|error| ShenkoError::conflict(format!("invalid installed child routes: {error}")))?;
        let mut input_provider_selection = provider_selection(input_binding.as_ref());
        input_provider_selection.quota = route.selection;
        drop(routing);
        let docket = Phase::bound("subject.attention_and_docket", binding);
        // Durable obligations and the attention decision travel with the
        // request: a commitment the subject already took is part of what it
        // is thinking about, not a note in a later prompt.
        let attention = store.current_subject_attention(state.agent_id)?;
        // External effects whose outcome is still unknown travel with the
        // request too: the subject cannot accept an uncertainty it was never
        // shown, and the sealed docket is what S1 checks the acceptance
        // against. The read is bounded; nothing here resends or resolves an
        // effect.
        let reconciliation_docket = store.open_reconciliation_docket(
            state.agent_id, shenko_store::reconcile::RECONCILIATION_DOCKET_ITEMS,
        )?;
        state.reconciliation_docket = reconciliation_docket.clone();
        drop(docket);
        let prepared = match prepare_context_with_hooks(state, events, hooks_ref).await {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                // Bounded: this wait ends and reports instead of blocking
                // forever behind a blocking worker an abort cannot stop.
                let _preparer_wait = shenko_store::timing::Span::new("subject.preparer_wait");
                match wait_for_context_preparer_bounded(state, cancel).await {
                    // Every outcome leaves the durable Planned step untouched:
                    // no S0 was sealed and no request was admitted, so the
                    // outer loop runs this same step again.
                    PreparerWait::Settled | PreparerWait::Cancelled | PreparerWait::Expired => {}
                }
                return Ok(None);
            }
            Err(ShenkoError::ResnapshotRequired { reason }) => {
                // No S0 seal or model admission exists. The outer loop yields
                // and rebuilds this same Planned step from durable staging.
                if let Some(suppressed) =
                    state.log_throttle.admit(crate::observability::LogSite::ProjectionMoved, std::time::Instant::now())
                {
                    info!(seq, %reason, suppressed,
                        "S0 source advanced; reprojecting the same planned step");
                }
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let schema_version = if input_provider_selection.quota.as_ref()
            .is_some_and(|selection| selection.max_output_tokens.is_some()) { 20 } else { 19 };
        let mut input = FrozenStepInput {
            schema_version,
            step_id,
            step_no: seq,
            direct_input_ids: crate::outbox::direct_inputs(&store, &state.head, &prepared.events)?,
            events: prepared.events,
            provider_binding: input_binding,
            child_provider_bindings: Some(child_provider_bindings),
            offered_tools: Some(prepared.offered_tools),
            payload: prepared.payload,
            context: prepared.context,
            semantic_wait: prepared.semantic_wait,
            identity: state.identity.clone(),
            identity_provider_revision: state.identity_service.revision().into(),
            request_id: EntityId::new(),
            hook_graph_ref: Some(hook_graph_ref),
            provider_selection: input_provider_selection,
            contributions: prepared.contributions,
            contribution_omissions: prepared.contribution_omissions,
            contribution_tokens: prepared.contribution_tokens,
            obligations: prepared.obligations,
            reconciliation_docket,
            attention,
        };
        step.input_plan_ref = Some(seal_input(&store, seq, &mut input)?);
        step.context_revision = Some(seq);
        step.state = SubjectStepState::Preparing;
        let expected = step.record_revision;
        step.record_revision = RecordRevision(expected.0 + 1);
        match commit_s0(state, step.clone(), &input) {
            Ok(_) => {}
            Err(ShenkoError::ResnapshotRequired { reason }) => {
                if let Some(suppressed) =
                    state.log_throttle.admit(crate::observability::LogSite::SnapshotMoved, std::time::Instant::now())
                {
                    info!(seq, %reason, suppressed,
                        "S0 CAS rejected a stale source; reprojecting the same planned step");
                }
                return Ok(None);
            }
            Err(error) => return Err(error),
        }
        input
    } else {
        resumed_input.ok_or_else(|| ShenkoError::conflict("missing validated S0"))?
    };
    let in_semantic_wait = input.semantic_wait.as_ref().is_some_and(SemanticWait::is_active);
    let input_identity = input.identity.clone();
    // A resumed AwaitingModel step consults its OWN durable receipts before
    // anything else: the terminal evidence decides whether the result
    // already exists, an unknown outcome is reconciled instead of replayed,
    // and a provably never-dispatched request is armed again. Nothing here
    // starts a second send on its own.
    let mut recovered: Option<(String, String)> = None;
    if step.state == SubjectStepState::RetryPending {
        let reference = step.retry_reason_ref.as_ref().ok_or_else(|| ShenkoError::conflict("missing retry evidence"))?;
        let evidence: SubjectRetryEvidence = serde_json::from_slice(&read_sealed(&store, reference)?)?;
        if Some(evidence.request_id) == step.active_request_id
            && matches!(evidence.fact, InferenceRetryFact::DispatchLost { .. }) {
            reselect_inference(state, InferenceReselection::Interrupted("prior dispatch lost its observation"))?;
            return Ok(None);
        }
    }
    if step.state == SubjectStepState::AwaitingModel {
        // Restore the ORIGINAL request identity with the broker before any
        // new admission. A request that may still be in flight keeps its
        // recoverable debt; a request whose terminal receipt already landed
        // is reconciled against that receipt, never re-sent.
        if let (Some(broker), Some(request_id)) =
            (state.broker.as_ref(), step.active_request_id)
        {
            let attempt = store.subject_request_attempt(request_id)?
                .ok_or_else(|| ShenkoError::conflict("awaiting request has no durable attempt"))?;
            // Armed is positive evidence that the send boundary did not pass.
            // Registering it as unknown would consume broker capacity forever.
            if attempt.state != SubjectRequestState::Armed {
            let sink = Arc::new(crate::subject_receipt::SubjectReceiptSink {
                store: Arc::clone(&state.store),
                agent_id: state.agent_id,
                step_id,
                request_id,
                input_plan_ref: step
                    .input_plan_ref
                    .clone()
                    .ok_or_else(|| ShenkoError::conflict("S0 input plan missing"))?,
                payload_digest: Digest::blake3(&serde_json::to_vec(&input.payload)?),
                provider_binding_digest: Digest::blake3(&serde_json::to_vec(
                    &input.provider_binding,
                )?),
                binding: input
                    .provider_binding
                    .clone()
                    .ok_or_else(|| ShenkoError::conflict("S0 provider binding missing"))?,
                payload: input.payload.clone(),
            });
            broker.register_recovered(sink).map_err(|error| {
                ShenkoError::conflict(format!("original request recovery failed: {error:#}"))
            })?;
            }
        }
        match recover_awaiting_model(state, &mut step, &input)? {
            AwaitingRecovery::Adopted { output, stop_reason } => {
                recovered = Some((output, stop_reason));
            }
            AwaitingRecovery::RetryRecorded => return Ok(None),
        }
    }
    let mut legacy_reasoning_result = false;
    let (model_output, stop_reason) = if let Some((output, stop_reason)) = recovered {
        (Some(output), stop_reason)
    } else if step.state == SubjectStepState::ResultRecorded {
        // The actual sealed result is authoritative; no broker admission on this path.
        let object = step
            .model_result_ref
            .as_ref()
            .ok_or_else(|| ShenkoError::conflict("missing recorded result"))?;
        let outcome = store.recorded_model_outcome(&step)?;
        let sealed = String::from_utf8(read_sealed(&store, object)?)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        if !sealed.trim().is_empty() {
            // 旧版可能把原生思考写进了非空 result。按原 request 对账，保留该引用供 R0 使用。
            if let Some(attempt) = store.subject_request_attempt(outcome.request_id)?
                && let Some(result) = crate::subject_receipt::read_terminal_result(&store, &attempt)
                    .map_err(|error| ShenkoError::storage(error.to_string()))?
                && let Some(response) = result.response
            {
                if attempt.step_id != step_id || attempt.agent_id != state.agent_id
                    || Some(&attempt.input_plan_ref) != step.input_plan_ref.as_ref()
                    || response.raw_response != outcome.raw_response || response.stop_reason != outcome.stop_reason
                { return Err(ShenkoError::conflict("recorded model response differs from its request receipt")); }
                legacy_reasoning_result = response.content.trim().is_empty();
                if (legacy_reasoning_result && response.reasoning.as_deref() != Some(sealed.as_str()))
                    || (!legacy_reasoning_result && response.content != sealed)
                { return Err(ShenkoError::conflict("recorded model text differs from its request receipt")); }
            } else {
                legacy_reasoning_result = outcome.chat_reasoning_only();
            }
        }
        (Some(sealed), outcome.stop_reason)
    } else {
        // The graph that dispatches must be the graph the request was sealed
        // under. A swap before the send plans the same inputs again under the
        // current graph; an existing result was adopted above without it.
        if let Some(sealed_ref) = input.hook_graph_ref.as_ref() {
            let sealed: serde_json::Value = serde_json::from_slice(&read_sealed(&store, sealed_ref)?)?;
            let sealed_digest = sealed.get("graph_digest").and_then(|value| value.as_str()).unwrap_or_default();
            let pinned = hooks_ref.map(|graph| graph.graph_digest().0.clone()).unwrap_or_default();
            if sealed_digest != pinned {
                reselect_inference(state, InferenceReselection::HookGraphChanged)?;
                return Ok(None);
            }
        }
        if step.state == SubjectStepState::Preparing {
            if let Some(reg) = hooks_ref {
                let dispatch = reg
                    .dispatch(&HookPayload::BeforeInference {
                        request_id: step_id,
                        agent_id: state.agent_id,
                        model: input
                            .provider_binding
                            .as_ref()
                            .map(|binding| binding.model())
                            .unwrap_or("unbound")
                            .into(),
                    })
                    .await;
                debug!(seq, hooks=%dispatch.results.len(), graph=%reg.graph_digest(), "PreModel hooks ran");
                if dispatch.stopped_early {
                    // A stop_unit contract cut the dispatch: the unit is not
                    // allowed, so nothing is submitted to the broker. The
                    // durable Preparing step stays resumable; reconciliation
                    // of the failing handler decides whether it retries.
                    return Err(ShenkoError::conflict(
                        "pre-inference hook dispatch stopped the unit; frozen preparation remains resumable",
                    ));
                }
            }
        }
        // Before dispatch, the frozen Preparing/RetryPending fact is sufficient
        // to resume. After dispatch, the broker owns the original receipt and
        // local transport lifetime independently of this decision-loop waiter.
        if cancel.is_cancelled() {
            return Ok(None);
        }
        let configured_broker = state
            .broker
            .as_ref()
            .ok_or_else(|| ShenkoError::other("no broker; frozen preparation remains resumable"))?;
        let binding = input.provider_binding.clone().ok_or_else(|| ShenkoError::Protocol(
            shenko_types::error::ProtocolError::new(
                "MODEL_PROVIDER_BINDING_MISMATCH", shenko_types::error::ErrorScope::Request,
                shenko_types::error::RetryStrategy::NewRevision,
            ).with_details(serde_json::json!({"reason":"S0 provider binding missing; request not dispatched"}))))?;
        // Resolve this exact seal, including on reopen with another configured
        // default. Selection and capability discovery run only for Planned S0;
        // an original request is never routed through the current policy.
        // A reconciled RetryPending step may re-bind
        // its new attempt's S0 to the currently installed broker (leaving all
        // historical attempt rows and their sealed S0 plans immutable).
        let selected_broker;
        let broker = if configured_broker.binding() == &binding {
            if step_retry_is_reconciled(&store, &step)?
                && reconciled_needs_capability_reseal(
                    &input,
                    configured_broker.binding(),
                    state.model_capabilities.as_deref(),
                )
            {
                if let Err(error) = rebind_reconciled_input(
                    &mut input,
                    configured_broker.binding(),
                    state.max_tokens,
                    state.model_capabilities.as_deref(),
                    rebind_input_limit(&store, &step, configured_broker.binding())?,
                ) {
                    reselect_unbindable(state, &step, error)?;
                    return Ok(None);
                }
                let rebound_ref = seal_input(&store, step.step_no, &mut input)?;
                step.input_plan_ref = Some(rebound_ref);
                // Fail-closed self-check: guarantee the re-sealed S0 passes
                // validate_resume -> frozen_input on any subsequent reopen
                // before mutating SQLite or arming an attempt.
                let _ = frozen_input(&store, &step)?;
            }
            configured_broker
        } else {
            match configured_broker.for_binding(&binding) {
                Ok(bound) => {
                    selected_broker = bound;
                    &selected_broker
                }
                Err(error) => {
                    if step_retry_is_reconciled(&store, &step)? {
                        if let Err(error) = rebind_reconciled_input(
                            &mut input,
                            configured_broker.binding(),
                            state.max_tokens,
                            state.model_capabilities.as_deref(),
                            rebind_input_limit(&store, &step, configured_broker.binding())?,
                        ) {
                            reselect_unbindable(state, &step, error)?;
                            return Ok(None);
                        }
                        let rebound_ref = seal_input(&store, step.step_no, &mut input)?;
                        step.input_plan_ref = Some(rebound_ref);
                        // Fail-closed self-check: guarantee the rebound S0 passes
                        // validate_resume -> frozen_input on any subsequent reopen
                        // before mutating SQLite or arming an attempt.
                        let _ = frozen_input(&store, &step)?;
                        configured_broker
                    } else {
                        return Err(ShenkoError::Protocol(ProtocolError::new(
                            "MODEL_PROVIDER_BINDING_MISMATCH", ErrorScope::Request, RetryStrategy::NewRevision,
                        ).with_details(serde_json::json!({
                            "reason": "the installed runtime cannot honour the original S0 binding; no dispatch",
                            "binding_error": format!("{error:#}"),
                        }))));
                    }
                }
            }
        };
        // A retry is a NEW attempt. The previous request identity is never
        // reused, so a spent, rejected or unknown request can never be
        // re-sent under its own name. The first attempt of a step uses the
        // identity sealed in S0.
        let deferred = store.deferred_subject_arm(&step);
        let request_id = match (step.state, deferred) {
            (SubjectStepState::RetryPending, Some((request, _))) => request,
            (SubjectStepState::RetryPending, None) => EntityId::new(),
            _ => step.active_request_id.unwrap_or(input.request_id),
        };
        // The send boundary in three reported parts: the admission that lets
        // a request out, the durable arm that survives a crash, and the hand-off
        // to the broker. A step that never dispatched was indistinguishable
        // from a step that never got here.
        // This one suspends, so it reports through a Span: a Phase may not
        // cross an await.
        let _gate = shenko_store::timing::Span::new("subject.quota_dispatch_gate");
        let claimed_send = match subject_quota_dispatch_gate(
            &store,
            broker,
            request_id,
            cancel,
            &state.quota_strategies,
            state.agent_id,
            input.provider_selection.quota.as_ref(),
        )
        .await
        {
            Ok(QuotaGate::Ready(send_id)) => send_id,
            Ok(QuotaGate::Cancelled) => return Ok(None),
            Err(error) => return Err(error),
        };
        drop(_gate);
        let _arm = shenko_store::timing::Phase::new("subject.arm");
        // Arm the attempt BEFORE any wire send. The request identity, the
        // sealed plan and the payload/binding digests commit first, so a
        // crash after the send still finds the original request.
        let input_plan_ref = step
            .input_plan_ref
            .clone()
            .ok_or_else(|| ShenkoError::conflict("S0 input plan missing"))?;
        let attempt = SubjectRequestAttempt {
            schema_version: 1,
            request_id,
            // Re-arming the SAME request identity keeps its attempt id: a
            // request that provably never dispatched may be armed again,
            // but it is never a second attempt under one identity.
            attempt_id: store
                .subject_request_attempt(request_id)?
                .map(|attempt| attempt.attempt_id)
                .or_else(|| deferred.map(|(_, attempt)| attempt))
                .unwrap_or_else(EntityId::new),
            agent_id: state.agent_id,
            step_id,
            send_id: claimed_send,
            state: SubjectRequestState::Armed,
            input_plan_ref,
            payload_digest: Digest::blake3(&serde_json::to_vec(&input.payload)?),
            provider_binding_digest: Digest::blake3(&serde_json::to_vec(&input.provider_binding)?),
            terminal: None, resolved_terminal: None,
            created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        let req = shenko_broker::request::InferenceRequest {
            request_id,
            agent_id: state.agent_id,
            conversation_id: state.agent_id,
            provider_binding: broker.binding().clone(),
            priority: if input.events.iter().any(InboxEvent::is_interactive) {
                shenko_broker::request::InferencePriority::Urgent
            } else {
                shenko_broker::request::InferencePriority::Subject
            },
            epoch: state.head.controller_epoch,
            payload: input.payload.clone(),
            result_tx: tx,
        };
        step.state = SubjectStepState::AwaitingModel;
        step.active_request_id = Some(request_id);
        let expected = step.record_revision;
        step.record_revision = RecordRevision(expected.0 + 1);
        // Claim exactly the send the quota gate armed, if any, in the
        // same transaction as the durable request identity.
        blocking_subject_write(|| store.upsert_step_arming_request(
            &step, &state.head, expected, claimed_send, &attempt,
        ))?;
        state.step = step.clone();
        // The receipt sink owns the durable send boundary and the terminal
        // provider evidence: both commit independently of whether this
        // waiting step is still alive.
        drop(_arm);
        let _submit = shenko_store::timing::Phase::new("subject.broker_submit");
        let sink = Arc::new(crate::subject_receipt::SubjectReceiptSink {
            store: Arc::clone(&state.store),
            agent_id: state.agent_id,
            step_id,
            request_id,
            input_plan_ref: attempt.input_plan_ref.clone(),
            payload_digest: attempt.payload_digest.clone(),
            provider_binding_digest: attempt.provider_binding_digest.clone(),
            binding: broker.binding().clone(),
            payload: input.payload.clone(),
        });
        // The streamed path is an ADDITIONAL ordered surface, never a
        // replacement: the same sealed request, the same receipt owner and
        // the same committed decision. Without a durable journal the subject
        // keeps the ordinary path, byte for byte.
        let submitted = match (&state.stream_journal, &state.stream_public) {
            (Some(journal), public) => {
                let identity = shenko_broker::stream::StreamIdentity {
                    // The committed projection uses the step id as the message
                    // identity and `text/0` as the part; a streamed chunk and
                    // the committed message therefore share one identity and
                    // the client absorbs instead of appending.
                    message_id: step_id.to_string(),
                    part_id: crate::outbox::TEXT_PART_ID.to_string(),
                    stream_id: request_id,
                    attempt_id: attempt.attempt_id,
                    literal_content: input.offered_tools.is_some(),
                    direct_content: !input.direct_input_ids.is_empty(),
                };
                broker.submit_stream_recorded(
                    req,
                    identity,
                    Some(Arc::clone(journal)),
                    public.clone(),
                    sink.clone(),
                )
            }
            (None, _) => broker.submit_recorded(req, sink.clone()),
        };
        drop(_submit);
        if let Err(error) = submitted {
            let unsent = error.downcast_ref::<ProtocolError>().is_some_and(|cause| {
                matches!(cause.code.as_str(), "BROKER_ADMISSION_CLOSED" | "BROKER_HANDOFF_CLOSED")
                    && cause.details["request_id"] == serde_json::json!(request_id)
                    && cause.details["enqueued"].as_bool() == Some(false)
            });
            // 停机可能落在持久化请求与提交之间。只有确认未入队并写入重试凭据后才能正常退出。
            if unsent && broker.stop_requested() && cancel.is_cancelled() {
                record_retry(state, InferenceRetryFact::NeverDispatched)?;
                return Ok(None);
            }
            let (fact, recovery) = if unsent {
                (InferenceRetryFact::NeverDispatched, Ok(()))
            } else {
                let fact = InferenceRetryFact::DispatchLost { reason: format!("broker admission rejected: {error:#}") };
                (fact, broker.register_recovered(sink))
            };
            let recorded = record_retry(state, fact);
            return Err(ProtocolError::new(
                "BROKER_ADMISSION_REJECTED", ErrorScope::Request, RetryStrategy::AfterReconcile,
            ).with_details(serde_json::json!({
                "request_id": request_id,
                "admission_error": format!("{error:#}"),
                "outcome": if unsent { "never_dispatched" } else { "unknown" },
                "unknown_charge_restored": !unsent && recovery.is_ok(),
                "recovery_error": recovery.err().map(|error| format!("{error:#}")),
                "retry_record_error": recorded.err().map(|error| format!("{error:#}")),
            })).into());
        }
        let _model_wait = shenko_store::timing::Span::new("subject.model_wait");
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                // Release this step's leased hook snapshot by actually leaving
                // execute_step. The durable AwaitingModel and original sink
                // survive; cancelling this waiter proves no remote outcome.
                return Ok(None);
            }
            _result = rx => _result
                .map_err(|_| ShenkoError::other("model outcome unknown; reconcile original request"))?,
        };
        if result.request_id != request_id {
            return Err(ShenkoError::conflict(
                "model result request identity mismatch",
            ));
        }
        if result_needs_new_input(state, &input, &result)? {
            return Ok(None);
        }
        admit_model_result(state, &input, &result, claimed_send)?;
        let (output, stop_reason) =
            record_model_evidence(&store, &mut step, &state.head, seq, request_id, &result)?;
        state.step = step.clone();
        (Some(output), stop_reason)
    };

    // Hook: PostModel. Fires after inference completes, before S1 commit.
    if let Some(reg) = hooks_ref {
        let dispatch = reg
            .dispatch(&HookPayload::AfterInference {
                request_id: step_id,
                stop_reason: stop_reason.clone(),
                output_tokens: model_output.as_ref().map(|o| o.len() as u64).unwrap_or(0),
            })
            .await;
        debug!(seq, hooks=%dispatch.results.len(), graph=%reg.graph_digest(), "PostModel hooks ran");
        if dispatch.stopped_early {
            // A stop_unit dispatch before S1 means the unit is not allowed:
            // no decision seal, commit or publication follows. The durable
            // ResultRecorded step keeps its terminal evidence resumable.
            return Err(ShenkoError::conflict(
                "post-inference hook dispatch stopped the unit; recorded result remains resumable",
            ));
        }
    }

    // S1 decision: commit decision + event disposition +
    // delegation intent + unique successor before the ledger write.
    let outcome = store.recorded_model_outcome(&step)?;
    let complete = outcome.is_complete();
    let output = if complete {
        let visible = model_output.as_deref().unwrap_or("");
        // 无新输入的纯思考可以前进，但原生思考从不授权控制行。
        let idle_thought = visible.trim().is_empty() && input.events.is_empty()
            && outcome.extract_reasoning().is_some();
        if legacy_reasoning_result || (visible.trim().is_empty() && outcome.tool_calls.is_empty() && !idle_thought) {
            Err(ShenkoError::Protocol(shenko_types::error::ProtocolError::new(
                "MODEL_RESULT_EMPTY",
                shenko_types::error::ErrorScope::Request,
                shenko_types::error::RetryStrategy::NewRevision,
            ).with_details(serde_json::json!({
                "reason": if input.offered_tools.is_some() { "本轮只有思考。请在 content 中写出完整回答，或调用本轮提供的工具。" } else { "本轮没有收到可见正文。请在 content 中直接写下完整结论与自己选择的控制行。原生思考已经保留。" }
            }))))
        } else if let Some(tools) = &input.offered_tools {
            let child_only = state
                .plugin_context
                .try_service::<crate::NativeChildService>()
                .map(|service| service.child_only_tools())
                .unwrap_or_default();
            crate::native_output::parse(step_id, outcome.result_ref.clone(), visible, &outcome, tools,
                &crate::native_output::DecisionContext { channels: &state.channels, events: &input.events, store: &store,
                    child_only: &child_only, source: &input.context.source, wait: input.semantic_wait.as_ref() },
                input.context.payload_layout.as_ref().is_some_and(|layout| layout.require_output_end))
                .map(|mut output| { output.direct_input_ids.clone_from(&input.direct_input_ids); output })
        } else {
            crate::output::parse_turn_output(
                step_id,
                step.model_result_ref
                    .clone()
                    .ok_or_else(|| ShenkoError::conflict("missing model result"))?,
                visible,
                &state.identity_service,
                &state.channels,
                input.semantic_wait.as_ref().map(|wait| wait.wait_id),
                input.context.payload_layout.as_ref().is_some_and(|layout| layout.require_output_end),
            )
        }
    } else {
        Err(ShenkoError::Protocol(incomplete_model_result_error(
            &stop_reason,
            input.payload.max_tokens,
        )))
    };
    // Bind authored model selections to THIS S0, before any S1 action can be
    // accepted. Invalid budget/transport selections use the same sourced R0
    // correction path as invalid controls, never an endless recorded-result loop.
    // Dispositions the subject wrote that the runtime did not record because
    // the event was already settled earlier in the lineage. They are told to
    // the subject after commit: dropping its decision silently makes a
    // re-presented event look handled by this step when it was not.
    let mut unrecorded_dispositions: Vec<EntityId> = Vec::new();
    let parsed = output.and_then(|output| {
        // An identity edit that does not fit the profile bounds is REFUSED,
        // never truncated: the subject is told and can correct it. The
        // refusal travels the same sourced correction path as any other
        // invalid control.
        for control in &output.controls {
            if let OutputAction::Identity { change } = &control.action {
                state.identity_service.check_change(change).map_err(|rejection| {
                    ShenkoError::Protocol(
                        shenko_types::error::ProtocolError::new(
                            "CONTROL_PROTOCOL_INVALID",
                            shenko_types::error::ErrorScope::Request,
                            shenko_types::error::RetryStrategy::NewRevision,
                        )
                        .with_details(serde_json::json!({
                            "line": control.spans.first().map(|span| span.line),
                            "reason": rejection.to_string(),
                        })),
                    )
                })?;
            }
        }
        // dispose 仍须命中本轮输入，已经处置的历史事件可幂等忽略。
        // 原生 obligation 已按调用核验来源，旧控制行也须遵守相同的历史边界。
        let selected_event_ids: Vec<String> = input
            .events
            .iter()
            .map(|event| event.event_id.to_string())
            .collect();
        for control in &output.controls {
            // The correction names the event the subject named AND the exact
            // selectable IDs of this step so the subject never has to guess.
            let (reason, named_key, named) = match &control.action {
                OutputAction::Dispose { spec } => {
                    let mut outside = None;
                    for event_id in spec.target_event_ids() {
                        if input.events.iter().any(|event| event.event_id == event_id) {
                            continue;
                        }
                        let is_real_event = state
                            .store
                            .inbox_event_original(state.agent_id, event_id)?
                            .is_some();
                        // 不在受注意力过滤、数量受限的 pending 页面中，不等于已结算。
                        // 必须查询事件精确的 disposition commit；DND 和分页都可能
                        // 把真正 pending 的事件藏在该页面之外。
                        if is_real_event
                            && state
                                .store
                                .event_disposition_commit(state.agent_id, event_id)?
                                .is_some()
                        {
                            unrecorded_dispositions.push(event_id);
                            info!(
                                seq,
                                event_id = %event_id,
                                "ignoring redundant [dispose] for already-settled historical event"
                            );
                            continue;
                        }
                        outside = Some(event_id);
                        break;
                    }
                    match outside {
                        None => continue,
                        Some(event_id) => (
                            "disposition names an event that was not selected into this step",
                            "event_id",
                            serde_json::json!(event_id),
                        ),
                    }
                }
                OutputAction::Obligation { spec } if input.offered_tools.is_none() => {
                    let Some(origin) = spec.origin_event_id else { continue };
                    if input.events.iter().any(|event| event.event_id == origin)
                        || store.obligation_origin_in_history(&input.context.source, origin)? { continue; }
                    ("obligation origin is outside the sealed branch history", "origin_event_id", serde_json::json!(origin))
                }
                _ => continue,
            };
            let mut details = serde_json::Map::new();
            details.insert("line".into(), serde_json::json!(control.spans.first().map(|span| span.line)));
            details.insert("reason".into(), serde_json::json!(reason));
            details.insert(named_key.into(), named);
            details.insert("selected_event_ids".into(), serde_json::json!(selected_event_ids));
            return Err(ShenkoError::Protocol(
                shenko_types::error::ProtocolError::new(
                    "CONTROL_PROTOCOL_INVALID",
                    shenko_types::error::ErrorScope::Request,
                    shenko_types::error::RetryStrategy::NewRevision,
                )
                .with_details(serde_json::Value::Object(details)),
            ));
        }
        // Accepting an unknown effect may only name a case this step was
        // actually shown, and may only cite evidence that case carries
        // (X11). Duplicate controls for one case are rejected before checking
        // live store state so malformed duplicate controls are never silently
        // merged. Anything else is an invalid control, not a runtime failure.
        let mut seen_reconcile_cases = std::collections::HashSet::new();
        for control in &output.controls {
            let OutputAction::Reconcile { spec } = &control.action else {
                continue;
            };
            if !seen_reconcile_cases.insert(spec.case_id) {
                return Err(ShenkoError::Protocol(
                    shenko_types::error::ProtocolError::new(
                        "CONTROL_PROTOCOL_INVALID",
                        shenko_types::error::ErrorScope::Request,
                        shenko_types::error::RetryStrategy::NewRevision,
                    )
                    .with_details(serde_json::json!({
                        "line": control.spans.first().map(|span| span.line),
                        "reason": "duplicate reconcile control for one case",
                        "case_id": spec.case_id,
                    })),
                ));
            }
            let Some(entry) = input
                .reconciliation_docket
                .iter()
                .find(|entry| entry.case.case_id == spec.case_id)
            else {
                return Err(ShenkoError::Protocol(
                    shenko_types::error::ProtocolError::new(
                        "CONTROL_PROTOCOL_INVALID",
                        shenko_types::error::ErrorScope::Request,
                        shenko_types::error::RetryStrategy::NewRevision,
                    )
                    .with_details(serde_json::json!({
                        "line": control.spans.first().map(|span| span.line),
                        "reason": "reconcile names a case that was not carried into this step",
                    })),
                ));
            };
            if spec
                .reason_refs
                .iter()
                .any(|reason| !entry.case.evidence_refs.contains(reason))
            {
                return Err(ShenkoError::Protocol(
                    shenko_types::error::ProtocolError::new(
                        "CONTROL_PROTOCOL_INVALID",
                        shenko_types::error::ErrorScope::Request,
                        shenko_types::error::RetryStrategy::NewRevision,
                    )
                    .with_details(serde_json::json!({
                        "line": control.spans.first().map(|span| span.line),
                        "reason": "reconcile cites evidence this case does not carry",
                    })),
                ));
            }
        }
        let mut delegations = Vec::new();
        for control in &output.controls {
            let intent = match &control.action {
                OutputAction::Delegate { text, definition } => {
                    let definition = definition.as_ref().ok_or_else(|| ShenkoError::Protocol(
                        ProtocolError::new(
                            "CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision,
                        ).with_details(serde_json::json!({
                            "line": control.spans.first().map(|span| span.line),
                            "reason": "native delegation is missing its typed definition",
                        }))
                    ))?;
                    // The tools sealed into this step are what the subject was
                    // given. Only an older step without them has the list alone.
                    let given = match &input.offered_tools {
                        Some(tools) => tools.iter().any(|tool| matches!(&tool.executor,
                            shenko_types::tool::ToolExecutor::Native { kind, definition_version, .. }
                                if *kind == definition.kind && *definition_version == definition.definition_version)),
                        None => crate::output::subject_delegable_kind(&definition.kind),
                    };
                    if !given {
                        return Err(ShenkoError::Protocol(
                            ProtocolError::new(
                                "CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision,
                            ).with_details(serde_json::json!({
                                "line": control.spans.first().map(|span| span.line),
                                "reason": "native definition is not subject-delegable; delegate a model child instead",
                            }))
                        ));
                    }
                    Some(DelegationIntent {
                        intent_id: control.action_id, goal: text.clone(), system_prompt: text.clone(),
                        model: None, capabilities: vec![], budget_hint: None, reply_grant: None,
                        definition: Some(definition.clone()),
                    })
                }
                OutputAction::DelegateModel { spec } => {
                    // 仅让出推理且终态回执明确允许时省略答复；读取证据失败仍保留原步。
                    let allow_missing_answer = match (spec.continue_task_id, spec.owner_answer.as_deref()) {
                        (Some(id), None) => {
                            let previous = store.get_task(id).map_err(|e| ShenkoError::storage(e.to_string()))?;
                            match previous {
                                Some(task) if task.agent_id == state.agent_id => store.model_child_answer_optional(&task)?,
                                _ => false,
                            }
                        }
                        _ => false,
                    };
                    let binding = input.provider_binding.as_ref().ok_or_else(|| {
                        ShenkoError::Protocol(
                            shenko_types::error::ProtocolError::new(
                                "CONTROL_PROTOCOL_INVALID",
                                shenko_types::error::ErrorScope::Request,
                                shenko_types::error::RetryStrategy::NewRevision,
                            )
                            .with_details(serde_json::json!({
                                "line": control.spans.first().map(|span| span.line),
                                "reason": "model child requires a sealed provider transport",
                            })),
                        )
                    })?;
                    let prepared = crate::model_child::prepare_model_delegation(
                        &store,
                        crate::model_child::ModelDelegationRequest {
                            agent_id: state.agent_id,
                            task_id: control.action_id,
                            step: &step,
                            spec: spec.as_ref(),
                            transport: binding,
                            child_provider_bindings: input.child_provider_bindings.as_deref(),
                            allow_missing_answer,
                        },
                    )
                    .map_err(|error| match error {
                        crate::model_child::ModelDelegationError::Protocol(reason) => {
                            ShenkoError::Protocol(
                                shenko_types::error::ProtocolError::new(
                                    "CONTROL_PROTOCOL_INVALID",
                                    shenko_types::error::ErrorScope::Request,
                                    shenko_types::error::RetryStrategy::NewRevision,
                                )
                                .with_details(serde_json::json!({
                                    "line": control.spans.first().map(|span| span.line),
                                    "reason": reason,
                                })),
                            )
                        }
                        crate::model_child::ModelDelegationError::Storage(detail) => {
                            ShenkoError::storage(detail)
                        }
                    })?;
                    Some(prepared)
                }
                _ => None,
            };
            if let Some(intent) = intent { delegations.push(intent); }
        }
        crate::model_child::check_continuation_allocations(&store, &delegations)
            .map_err(|error| ShenkoError::Protocol(ProtocolError::new(
                "CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision,
            ).with_details(serde_json::json!({"reason":error.to_string()}))))?;
        Ok((output, delegations))
    });
    let (output, decision_delegation_intents) = match parsed {
        Ok(parsed) => parsed,
        Err(ShenkoError::Protocol(error))
            if matches!(
                error.code.as_str(),
                "CONTROL_PROTOCOL_INVALID" | "MODEL_RESULT_INCOMPLETE" | "MODEL_RESULT_EMPTY"
            ) =>
        {
            replace_rejected_output(state, input, model_output.as_deref().unwrap_or(""), error, cancel, hooks_ref).await?;
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    // P1: validate terminal targets against S0 membership before constructing
    // the decision. An invalid target must route through the correction path,
    // not abort the loop after the step is already ResultRecorded.
    if output.controls.iter().any(|control| matches!(control.action, OutputAction::ObligationTerminal { .. })) {
        for control in &output.controls {
            if let OutputAction::ObligationTerminal { change } = &control.action {
                if !input.obligations.iter().any(|item| item.obligation_id == change.obligation_id) {
                    let error = shenko_types::error::ProtocolError::new(
                        "CONTROL_PROTOCOL_INVALID",
                        shenko_types::error::ErrorScope::Request,
                        shenko_types::error::RetryStrategy::NewRevision,
                    )
                    .with_details(serde_json::json!({
                        "reason": "obligation terminal target was not shown in this step's S0",
                        "obligation_id": change.obligation_id,
                    }));
                    replace_rejected_output(state, input, model_output.as_deref().unwrap_or(""), error, cancel, hooks_ref).await?;
                    return Ok(None);
                }
            }
        }
    }
    // ResultRecorded (including real CAS bytes) is already durable before hooks/S1.
    step.state = SubjectStepState::Committed;
    step.record_revision = RecordRevision(step.record_revision.0 + 1);

    // Hook: PreEffect. Fires before S1 commit is written to the ledger.
    if let Some(reg) = hooks_ref {
        let dispatch = reg
            .dispatch(&HookPayload::BeforeOperation {
                operation_id: step_id,
                operation_name: format!("commit_step/{seq}"),
            })
            .await;
        debug!(seq, hooks=%dispatch.results.len(), graph=%reg.graph_digest(), "PreEffect hooks ran");
        if dispatch.stopped_early {
            // A stop_unit dispatch before the S1 commit means the unit is not
            // allowed: no decision intents, head advance or outbox message.
            // The durable ResultRecorded step stays resumable.
            return Err(ShenkoError::conflict(
                "pre-commit hook dispatch stopped the unit; recorded result remains resumable",
            ));
        }
    }

    let mut memory_candidates = vec![];
    let mut publication_intents = vec![];
    let mut policy_intents = vec![];
    let mut identity_changes = vec![];
    let mut identity_action_ids = vec![];
    let mut identity_restore: Option<(EntityId, u64)> = None;
    let mut disposition_specs = vec![];
    let mut obligation_intents: Vec<PendingObligation> = vec![];
    let mut dialogue_intents: Vec<DialogueIntent> = vec![];
    let mut unknown_acknowledgements: Vec<
        shenko_types::evidence::ReconciliationAcknowledgement,
    > = vec![];
    let mut superseded_acknowledgements: Vec<(
        EntityId,
        shenko_types::evidence::ReconciliationState,
    )> = vec![];
    let mut attention_policy: Option<AttentionPolicy> = None;
    let mut steer_specs = vec![];
    for control in &output.controls {
        match &control.action {
            OutputAction::Remember { text, supersedes_entry_id, knowledge_kind, applicability, sources, page } => {
                let content_ref = seal_step_object(
                    &store,
                    seq,
                    text.as_bytes(),
                    "text/plain",
                    "memory_intents",
                    "text",
                    1,
                )?;
                memory_candidates.push((
                    MemoryIntent {
                        intent_id: control.action_id,
                        kind: MemoryIntentKind::Save,
                        scope: "personal".into(),
                        content_ref: Some(content_ref),
                        supersedes_entry_id: *supersedes_entry_id,
                        knowledge_kind: knowledge_kind.clone(),
                        applicability: applicability.clone(),
                        sources: sources.clone(),
                        page: page.clone(),
                    },
                    text.clone(),
                ));
            }
            OutputAction::Reply { target, text } if !text.trim().is_empty() || target.image.is_some() => {
                publication_intents.push(shenko_types::subject::PublicationIntent {
                    intent_id: control.action_id,
                    target: target.clone(),
                    content: text.clone(),
                    reply_grant_id: None,
                });
            }
            OutputAction::ChannelOp { target, operation, params } => {
                // A management operation rides the publication ledger: the
                // intent carries the canonical operation document, the common
                // consumer describes and dispatches it, and the receipt
                // settles exactly this effect.
                publication_intents.push(shenko_types::subject::PublicationIntent {
                    intent_id: control.action_id,
                    target: target.clone(),
                    content: shenko_types::channel::channel_operation_content(operation, params),
                    reply_grant_id: None,
                });
            }
            OutputAction::Identity { change } => {
                identity_changes.push(change.clone());
                identity_action_ids.push(control.action_id);
            }
            OutputAction::IdentityRestore { target_revision } => {
                identity_restore = Some((control.action_id, *target_revision));
            }
            OutputAction::SemanticWait { change, .. } => {
                policy_intents.push(PolicyIntent {
                    intent_id: control.action_id,
                    kind: PolicyKind::SemanticWait { change: change.clone() },
                    description: "subject semantic wait".into(),
                    target_revision: None,
                    resource_share: None,
                });
            }
            OutputAction::ObligationTerminal { change } => {
                policy_intents.push(PolicyIntent {
                    intent_id: control.action_id,
                    kind: PolicyKind::ObligationTerminal { change: change.clone() },
                    description: "subject obligation terminal change".into(),
                    target_revision: None,
                    resource_share: None,
                });
            }
            OutputAction::Dispose { spec } => {
                disposition_specs.push((control.action_id, spec.clone()));
            }
            OutputAction::Obligation { spec } => {
                obligation_intents.push(PendingObligation {
                    obligation_id: control.action_id,
                    description: spec.description.clone(),
                    depends_on_task_id: spec.depends_on_task_id,
                    resume_condition: spec.resume_condition.clone().unwrap_or_default(),
                    origin_event_id: spec.origin_event_id,
                    due_at: spec.due_at,
                });
            }
            OutputAction::Dialogue { spec } => {
                dialogue_intents.push(DialogueIntent {
                    intent_id: control.action_id,
                    target_task_id: spec.target_task_id,
                    message: spec.message.clone(),
                    in_reply_to: spec.in_reply_to,
                    direction: spec.direction,
                });
            }
            OutputAction::Participation { spec, target } => {
                let target = target.clone().or_else(|| input.events.iter().find(|event| event.event_id == spec.event_id)
                    .and_then(|event| spec.target(event))).ok_or_else(|| ShenkoError::conflict("参与决定缺少可验证的来源会话"))?;
                policy_intents.push(PolicyIntent { intent_id: control.action_id,
                    kind: PolicyKind::Participation { spec: spec.clone(), target }, description: spec.reason.clone(), target_revision: None, resource_share: None });
            }
            OutputAction::Dnd { spec } => {
                attention_policy = Some(AttentionPolicy {
                    intent_id: control.action_id,
                    state: spec.state,
                    phase: spec.phase,
                    sources: spec.sources.clone(),
                    tasks: spec.tasks.clone(),
                    penetration: spec.penetration.clone(),
                    reason: spec.reason.clone(),
                    review_after: spec.review_after,
                    created_step_id: step_id,
                });
            }
            OutputAction::TaskCancel { .. } => {}
            OutputAction::Steer { spec } => {
                steer_specs.push((control.action_id, spec.clone()));
            }
            OutputAction::Policy { spec } => {
                // The subject asks about its own runtime policy. The request is
                // durable; an installation without that dispatcher records it
                // as an unbound capability the subject can see.
                let kind = match spec.kind {
                    shenko_types::output::PolicyRequestKind::ResourceShare => {
                        PolicyKind::ResourceShare
                    }
                    shenko_types::output::PolicyRequestKind::UpdatePolicy => {
                        PolicyKind::UpdatePolicy
                    }
                    shenko_types::output::PolicyRequestKind::NetworkPolicy => {
                        PolicyKind::NetworkPolicy
                    }
                };
                policy_intents.push(PolicyIntent {
                    intent_id: control.action_id,
                    kind,
                    description: spec.description.clone(),
                    target_revision: spec.target_revision,
                    resource_share: spec.resource_share.clone(),
                });
            }
            OutputAction::Reconcile { spec } => {
                match store.reconciliation_case(spec.case_id)? {
                    Some(case)
                        if matches!(
                            case.state,
                            shenko_types::evidence::ReconciliationState::Resolved
                                | shenko_types::evidence::ReconciliationState::AcknowledgedUnknown
                        ) =>
                    {
                        superseded_acknowledgements.push((spec.case_id, case.state));
                        warn!(
                            seq,
                            case_id = %spec.case_id,
                            current_state = ?case.state,
                            "skipping reconciliation acknowledgement for case already decided after S0 seal"
                        );
                    }
                    _ => {
                        unknown_acknowledgements.push(
                            shenko_types::evidence::ReconciliationAcknowledgement {
                                case_id: spec.case_id,
                                acknowledgement_id: control.action_id,
                                reason_refs: spec.reason_refs.clone(),
                                remaining_impact: spec.remaining_impact.clone(),
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }
    let identity_intent = if let Some((action_id, target_revision)) = identity_restore {
        let current = input_identity.as_ref().ok_or_else(|| {
            ShenkoError::conflict("identity restore requires initialized S0 profile")
        })?;
        let target = store
            .identity_at_revision(state.agent_id, target_revision)?
            .ok_or_else(|| {
                ShenkoError::conflict(format!(
                    "identity restore target revision {target_revision} does not exist"
                ))
            })?;
        let provenance = step_identity_provenance(&input.events, Some(target_revision));
        shenko_identity::DefaultIdentityPolicy::restore_to(
            current,
            &target,
            IdentitySource::Subject {
                step_id,
                step_no: seq,
            },
            Some(provenance),
        )
        .map(|proposed| IdentityIntent {
            intent_id: action_id,
            action_ids: vec![action_id],
            expected_revision: current.revision,
            provider_revision: state.identity_service.revision().into(),
            proposed,
        })
    } else if identity_changes.is_empty() {
        None
    } else {
        let current = input_identity.as_ref().ok_or_else(|| {
            ShenkoError::conflict("identity edit requires initialized S0 profile")
        })?;
        state
            .identity_service
            .revise(
                current,
                &identity_changes,
                IdentitySource::Subject {
                    step_id,
                    step_no: seq,
                },
            )
            .map(|mut proposed| {
                proposed.provenance = Some(step_identity_provenance(&input.events, None));
                IdentityIntent {
                    intent_id: identity_action_ids[0],
                    action_ids: identity_action_ids,
                    expected_revision: current.revision,
                    provider_revision: state.identity_service.revision().into(),
                    proposed,
                }
            })
    };

    // Every selected event is disposed explicitly. An event the model did
    // not mention stays UNDECIDED, never silently dropped: the disposition
    // index has to show what the subject did with each input. The harness
    // does not settle it for the subject either — "我还没想好" is a
    // legitimate state, and a deferred input keeps coming back
    // until the subject disposes of it or its attention policy holds it.
    let mut authored: std::collections::HashMap<EntityId, EventDisposition> =
        std::collections::HashMap::new();
    // 沿用本轮普通延后复查的时间窗。只补齐有优先级的待复查输入，保留原始控制和显式时刻。
    let review_at = chrono::Utc::now() + chrono::Duration::seconds(20);
    for (_action_id, spec) in &disposition_specs {
        let reason = match spec.reason.as_deref().map(str::trim).filter(|text| !text.is_empty()) {
            Some(_) => spec.reason.clone(),
            None if spec.disposition != Disposition::Acknowledged => Some("no action needed".to_owned()),
            None => spec.reason.clone(),
        };
        for event_id in spec.target_event_ids() {
            authored.insert(
                event_id,
                EventDisposition {
                    event_id,
                    disposition: spec.disposition,
                    reason: reason.clone(),
                    priority: spec.priority,
                    review_after: spec.review_after.or_else(|| {
                        (spec.disposition == Disposition::Deferred && spec.priority.is_some()).then_some(review_at)
                    }),
                },
            );
        }
    }
    // When this step issued outbound publications (`[reply]`), give external
    // channels a short settlement window (20s) before system-auto-deferred
    // unmentioned events rotate back, preventing 0s double-reply races while
    // preserving Decision 0011 §4 (`Deferred`, never silently ignored).
    let events = input.events.as_slice();
    let auto_defer_review_after = (!publication_intents.is_empty()).then_some(review_at);
    let direct_tool_ids: Vec<EntityId> = events
        .iter()
        .filter(|event| store.is_direct_native_tool_result(event))
        .map(|event| event.event_id)
        .collect();
    let preserved_direct_deferrals: std::collections::HashMap<EntityId, EventDisposition> =
        if direct_tool_ids.is_empty() {
            std::collections::HashMap::new()
        } else {
            store
                .prior_deferral_dispositions(state.agent_id, &direct_tool_ids)?
                .into_iter()
                .filter(|prior| !is_system_auto_defer_reason(prior.reason.as_deref()))
                .map(|prior| (prior.event_id, prior))
                .collect()
        };
    let mut event_dispositions = Vec::with_capacity(events.len());
    let mut skipped_prior_dispositions = 0usize;
    let subject_authored: std::collections::HashSet<EntityId> = authored.keys().copied().collect();
    for disposition in dispositions_for_events(
        events,
        &mut authored,
        auto_defer_review_after,
        |event| {
            store.is_direct_native_tool_result(event)
                && !preserved_direct_deferrals.contains_key(&event.event_id)
        },
        &preserved_direct_deferrals,
    ) {
        if store
            .event_disposition_commit(state.agent_id, disposition.event_id)?
            .is_some()
        {
            skipped_prior_dispositions += 1;
            if subject_authored.contains(&disposition.event_id) {
                unrecorded_dispositions.push(disposition.event_id);
            }
            continue;
        }
        event_dispositions.push(disposition);
    }
    if skipped_prior_dispositions > 0 {
        warn!(
            seq,
            skipped_prior_dispositions,
            remaining_dispositions = event_dispositions.len(),
            "skipping already terminally disposed lineage events carried in frozen S0"
        );
    }

    // The live steers this result actually adopted. Each one is sealed on
    // its own, bound to the admitted submission and to the event that
    // carried it; the store re-checks that binding at S1.
    let mut applied_steering_refs = vec![];
    for (_action_id, spec) in &steer_specs {
        let event = events
            .iter()
            .find(|event| {
                event
                    .payload
                    .get("submission_id")
                    .and_then(|value| value.as_str())
                    == Some(spec.submission_id.as_str())
            })
            .ok_or_else(|| {
                ShenkoError::conflict(
                    "steering names a submission that was not selected into this step",
                )
            })?;
        let mode = event
            .payload
            .get("mode")
            .and_then(|value| value.as_str())
            .unwrap_or_default()
            .to_owned();
        let record = shenko_types::subject::AppliedSteeringRecord {
            schema_version: 1,
            steer_submission_id: spec.submission_id.clone(),
            steer_event_id: event.event_id,
            mode,
            decided_at_step_id: step_id,
        };
        applied_steering_refs.push(seal_step_object(
            &store,
            seq,
            &serde_json::to_vec(&record)?,
            "application/json",
            "applied_steering",
            "AppliedSteeringRecord",
            1,
        )?);
    }

    // 决定对象没有自引用；后继身份在 CAS 决定与数据库事务中保持一致。
    // schema_version 9: the sealed decision can also carry the subject's
    // explicit acceptance of an unknown external effect (X11).
    // Schema 8 (versioned PublicationTarget only) is still admitted by the
    // Store, so already sealed decisions keep their meaning. See
    // shenko_store::channel::DECISION_SCHEMA_VERSION.
    let mut decision = StepDecision {
        schema_version: shenko_store::channel::DECISION_SCHEMA_VERSION,
        step_id,
        output: output.clone(),
        identity_intent,
        input_plan_ref: step
            .input_plan_ref
            .clone()
            .ok_or_else(|| ShenkoError::conflict("missing input plan"))?,
        model_result_ref: step.model_result_ref.clone(),
        applied_steering_refs,
        event_dispositions,
        delegated_task_intents: decision_delegation_intents.clone(),
        child_dialogue_intents: dialogue_intents,
        memory_intents: memory_candidates.iter().map(|(i, _)| i.clone()).collect(),
        policy_intents,
        publication_intents: publication_intents.clone(),
        pending_obligations: obligation_intents,
        unknown_acknowledgements,
        attention_policy,
        evidence_refs: vec![],
        successor_step_id: next_step_id,
    };
    #[cfg(test)]
    if let Ok(inject) = S1_DELEGATION_FAULT.try_get() {
        inject(&mut decision.delegated_task_intents[0]);
    }
    let decision_bytes = serde_json::to_vec(&decision)?;
    step.decision_ref = Some(seal_step_object(
        &store,
        seq,
        &decision_bytes,
        "application/json",
        "decisions",
        "StepDecision",
        shenko_store::channel::DECISION_SCHEMA_VERSION,
    )?);

    // The S1 write is the only point where a step becomes durable progress:
    // "the subject is working" and "the subject is stuck in front of its own
    // ledger" look the same without a bound on it.
    let commit = |step: &SubjectStep| blocking_subject_write(|| {
        let _s1 = shenko_store::timing::Phase::new("subject.s1_commit");
        store.commit_step_and_advance_head(step, &state.head, next_step_id)
    });
    // Close the TOCTOU window between the pre-S1 case read and the SQLite
    // transaction with a single bounded retry if a reconciliation case settled
    // concurrently before S1 acquired the write lock, provided no quorum-chosen
    // prepared transition already reserved this branch successor position.
    // A concurrent writer on the shared Store connection can still move the
    // seal witness inside that window; the retry re-plans the same sealed
    // step instead of ending the loop for a restart.
    let committed = match commit_s1_snapshot_retry(&commit, &step, seq, cancel).await {
        Ok(None) => return Ok(None),
        Ok(Some(value)) => Ok(value),
        Err(error) => Err(error),
    };
    let committed = match committed {
        Err(ShenkoError::Conflict(err))
            if !decision.unknown_acknowledgements.is_empty()
                && !store.has_prepared_step_transition(&state.head)? =>
        {
            let mut remaining = Vec::with_capacity(decision.unknown_acknowledgements.len());
            let mut newly_superseded = false;
            for ack in &decision.unknown_acknowledgements {
                match store.reconciliation_case(ack.case_id)? {
                    Some(case)
                        if matches!(
                            case.state,
                            shenko_types::evidence::ReconciliationState::Resolved
                                | shenko_types::evidence::ReconciliationState::AcknowledgedUnknown
                        ) =>
                    {
                        superseded_acknowledgements.push((ack.case_id, case.state));
                        newly_superseded = true;
                        warn!(
                            seq,
                            case_id = %ack.case_id,
                            current_state = ?case.state,
                            "skipping reconciliation acknowledgement for case already decided after S0 seal"
                        );
                    }
                    _ => remaining.push(ack.clone()),
                }
            }
            if newly_superseded {
                decision.unknown_acknowledgements = remaining;
                let decision_bytes = serde_json::to_vec(&decision)?;
                step.decision_ref = Some(seal_step_object(
                    &store,
                    seq,
                    &decision_bytes,
                    "application/json",
                    "decisions",
                    "StepDecision",
                    shenko_store::channel::DECISION_SCHEMA_VERSION,
                )?);
                match commit_s1_snapshot_retry(&commit, &step, seq, cancel).await {
                    Ok(None) => return Ok(None),
                    Ok(Some(value)) => Ok(value),
                    Err(error) => Err(error),
                }
            } else {
                Err(ShenkoError::Conflict(err))
            }
        }
        other => other,
    };
    match committed {
        Ok(receipt) => {
            // 只在提交明确成功后采用内存状态并发布。
            let adopt = Phase::bound("subject.adopt_commit", binding);
            let (head, successor) = store.load_subject(state.agent_id)?;
            state.head = head;
            state.step = successor;
            // The reminder this step's request carried is answered here, and
            // only here: the committed step is the evidence that the assembled
            // context was dispatched. A refused, aborted or restarted assembly
            // never reaches this line, so the reminder stays available; the
            // durable answer keeps a successful retry inside the same window
            // from repeating it. The commit is already durable, so a journal
            // that cannot record the answer is reported, not rolled back.
            if !unrecorded_dispositions.is_empty() {
                unrecorded_dispositions.sort();
                unrecorded_dispositions.dedup();
                store.journal_runtime_error(
                    state.agent_id,
                    shenko_store::RuntimeErrorContext {
                        kind: "disposition_not_recorded".into(),
                        source_module: module_path!().into(),
                        message: format!(
                            "step {seq}: your disposition of {} event(s) was not recorded, because each was already disposed earlier in this lineage (for example before a recovery fork). The earlier disposition stands; the rest of the step was committed.",
                            unrecorded_dispositions.len()
                        ),
                        step_no: Some(seq),
                        task_id: None,
                        extra: serde_json::json!({ "event_ids": unrecorded_dispositions }),
                    },
                );
            }
            if !superseded_acknowledgements.is_empty() {
                superseded_acknowledgements.sort_by_key(|(case_id, _)| *case_id);
                superseded_acknowledgements.dedup_by_key(|(case_id, _)| *case_id);
                let cases: Vec<serde_json::Value> = superseded_acknowledgements
                    .iter()
                    .map(|(case_id, current_state)| {
                        serde_json::json!({
                            "case_id": case_id,
                            "current_state": current_state,
                        })
                    })
                    .collect();
                store.journal_runtime_error(
                    state.agent_id,
                    shenko_store::RuntimeErrorContext {
                        kind: "reconciliation_acknowledgement_superseded".into(),
                        source_module: module_path!().into(),
                        message: format!(
                            "step {seq}: your acknowledgement of {} reconciliation case(s) was skipped because each was already decided before S1 committed. The authoritative case state stands; the rest of the step was committed.",
                            superseded_acknowledgements.len()
                        ),
                        step_no: Some(seq),
                        task_id: None,
                        extra: serde_json::json!({ "cases": cases }),
                    },
                );
            }
            if let Some(reminder) = state.pending_reminder.take() {
                if let Err(error) = state.context_registry.acknowledge_rollover_reminder(&reminder) {
                    warn!(%error, window=%reminder.window, "committed request could not record its notebook reminder");
                }
            }
            let committed_outcome = store.recorded_model_outcome(&step)?;
            state.previous_input_tokens = observed_input_tokens(&committed_outcome, input.provider_binding.as_ref());
            let reasoning_obs = committed_outcome.inspect_reasoning();
            let reasoning_window = state.reasoning_window.record(
                reasoning_obs.text.is_some(),
                &committed_outcome.stop_reason,
            );
            info!(
                seq,
                step_id = %step_id,
                stop_reason = %committed_outcome.stop_reason,
                tool_calls = committed_outcome.tool_calls.len(),
                reasoning_present = reasoning_obs.text.is_some(),
                reasoning_bytes = reasoning_obs.bytes,
                reasoning_status = reasoning_obs.status().as_str(),
                reasoning_source = reasoning_obs.source.as_str(),
                window_steps = reasoning_window.window_steps,
                window_capacity = reasoning_window.window_capacity,
                window_empty = reasoning_window.window_empty,
                window_empty_rate = format_args!("{:.4}", reasoning_window.window_empty_rate()),
                window_tool_calls = reasoning_window.window_tool_calls,
                window_tool_calls_empty = reasoning_window.window_tool_calls_empty,
                window_tool_calls_empty_rate = format_args!("{:.4}", reasoning_window.window_tool_calls_empty_rate()),
                total_steps = reasoning_window.total_steps,
                total_empty = reasoning_window.total_empty,
                "subject step committed reasoning telemetry"
            );
            state.previous_input_binding = input.provider_binding.clone();
            state.previous_estimated_input_tokens = input.context.estimated_input_tokens;
            state.previous_window_id = Some(input.context.source.window_id);
            state.semantic_wait = store.semantic_wait(state.agent_id)?;
            state.semantic_wait_receipt = store.semantic_wait_receipt(step_id)?;
            let now = chrono::Utc::now();
            state.recent_rounds.record(now, crate::own_time::Round::of(&decision.output, &input.events));
            let step_tool_errors = tool_error_notices(seq, &decision.output);
            if !step_tool_errors.is_empty() {
                state.consecutive_tool_error_steps =
                    state.consecutive_tool_error_steps.saturating_add(1);
                let active_wait = state.semantic_wait.as_ref().filter(|wait| wait.is_active());
                let wants_quiet = active_wait.is_some_and(|wait| {
                    crate::own_time::chose_quiet(&decision.output)
                        || state.quiet_wait == Some(wait.wait_id)
                });
                match crate::own_time::tool_error_backoff(state.consecutive_tool_error_steps) {
                    Some(delay) => {
                        // Do not latch a brand-new quiet wait from a step with a
                        // rejected tool call, and never let the step fall into
                        // long quiet sleep without giving the subject a prompt
                        // remediation turn.
                        state.quiet_wait = crate::own_time::quiet_wait_preserving_existing(
                            state.quiet_wait,
                            state.semantic_wait.as_ref(),
                        );
                        state.quiet = if wants_quiet && !delay.is_zero() {
                            active_wait.map(|wait| {
                                crate::own_time::Quiet::backoff(
                                    wait,
                                    input.context.source.leaf_seq,
                                    now,
                                    delay,
                                )
                            })
                        } else {
                            None
                        };
                        state.last_step_quiet_withheld = wants_quiet;
                    }
                    None => {
                        // Consecutive ToolError quiet-block budget exhausted:
                        // fall back to bounded quiet (capped by original
                        // deadline_at, never renewed) so a repeating rejection
                        // cannot spin indefinitely.
                        state.quiet_wait = crate::own_time::quiet_wait(
                            state.quiet_wait,
                            state.semantic_wait.as_ref(),
                            &decision.output,
                        );
                        state.last_step_quiet_withheld = false;
                        let mut quiet_read_up_to = input.context.source.leaf_seq;
                        if wants_quiet {
                            warn!(
                                seq,
                                streak = state.consecutive_tool_error_steps,
                                "consecutive ToolError quiet-block budget exhausted; allowing bounded quiet up to original wait deadline"
                            );
                            match store.record_runtime_error(
                                state.agent_id,
                                shenko_store::RuntimeErrorContext {
                                    kind: "tool_error_quiet_block_exhausted".into(),
                                    source_module: module_path!().into(),
                                    message: format!(
                                        "step {seq}: {} consecutive steps contained ToolError alongside quiet wait; allowing bounded quiet up to the existing wait deadline to avoid an infinite retry loop",
                                        state.consecutive_tool_error_steps
                                    ),
                                    step_no: Some(seq),
                                    task_id: None,
                                    extra: serde_json::json!({
                                        "consecutive_tool_error_steps": state.consecutive_tool_error_steps,
                                        "rejected_tools": step_tool_errors.iter().map(|e| &e.tool_name).collect::<Vec<_>>(),
                                    }),
                                },
                            ) {
                                Ok(recorded) => {
                                    // Advance `read_up_to` past this exhaustion notice so it
                                    // does not immediately self-wake the very quiet pause
                                    // entered to stop the retry loop. Any subsequent runtime
                                    // error or new inbox message still wakes immediately.
                                    let recorded_seq = u64::try_from(recorded.seq).unwrap_or(u64::MAX);
                                    quiet_read_up_to = Some(quiet_read_up_to.unwrap_or(0).max(recorded_seq));
                                }
                                Err(error) => {
                                    warn!(
                                        agent_id = %state.agent_id,
                                        %error,
                                        "failed to record tool_error_quiet_block_exhausted runtime error"
                                    );
                                }
                            }
                        }
                        state.quiet = active_wait
                            .filter(|wait| state.quiet_wait == Some(wait.wait_id))
                            .map(|wait| {
                                crate::own_time::Quiet::until(
                                    wait,
                                    quiet_read_up_to,
                                    now,
                                )
                            });
                    }
                }
                state.last_step_tool_errors = step_tool_errors;
            } else {
                state.consecutive_tool_error_steps = 0;
                state.last_step_tool_errors.clear();
                state.last_step_quiet_withheld = false;
                state.quiet_wait = crate::own_time::quiet_wait(
                    state.quiet_wait,
                    state.semantic_wait.as_ref(),
                    &decision.output,
                );
                state.quiet = state
                    .semantic_wait
                    .as_ref()
                    .filter(|wait| {
                        state.quiet_wait == Some(wait.wait_id)
                            && crate::own_time::settles(&decision.output, &input.events)
                    })
                    .map(|wait| {
                        crate::own_time::Quiet::until(wait, input.context.source.leaf_seq, now)
                    });
            }

            // Read our committed receipt, not latest profile. Its revision and
            // typed conflict were settled atomically with this exact S1.
            let identity_receipt = store
                .identity_receipt(step_id)?
                .ok_or_else(|| ShenkoError::conflict("S1 identity receipt missing"))?;
            let identity_revision = identity_receipt.outcome.revision();
            state.identity_receipt = Some(identity_receipt);
            drop(adopt);

            let publish = Phase::bound("subject.publish", binding);
            // Outbound path — publish ONLY after the S1 commit succeeded.
            // Committed-only publication: never show a thought
            // that is not durably recorded, or a retried step could show a
            // different one.
            if model_output.is_some() {
                if let Some(tx) = &state.outbox_tx {
                    let _ = tx.send(OutboxMessage {
                        origin: store.step_output_origin(state.agent_id, &step)?,
                        kind: crate::outbox::content_kind(&decision.output).into(),
                        step: seq,
                        step_id,
                        commit_ref: receipt.commit_ref.clone(),
                        replay_seq: receipt.commit_ref.seq.0,
                        text: decision.output.text.clone(),
                        publications: publication_intents.clone(),
                        identity_revision,
                    });
                }
            }

            if seq % 50 == 0 || !events.is_empty() {
                debug!(
                    seq,
                    events=%events.len(),
                    in_wait=in_semantic_wait,
                    has_model=model_output.is_some(),
                    commit=%receipt.commit_ref,
                    "S1 committed"
                );
            }

            drop(publish);
            // Hook: PostEffect. Fires after S1 is durably committed.
            if let Some(reg) = hooks_ref {
                let _post = Span::bound("subject.post_effect", binding);
                let dispatch = reg
                    .dispatch(&HookPayload::AfterOperation {
                        operation_id: step_id,
                        outcome: "committed".to_string(),
                        effect_status: format!("commit/{seq}"),
                    })
                    .await;
                debug!(seq, hooks=%dispatch.results.len(), graph=%reg.graph_digest(), "PostEffect hooks ran");
            }

            let cancellations = Phase::bound("subject.task_cancellations", binding);
            let native = state.plugin_context.try_service::<crate::NativeChildService>().ok();
            crate::NativeChildService::dispatch_ready_task_cancellations(&store, native.as_ref())
                .map_err(|error| ShenkoError::other(format!("task cancellation dispatch failed: {error:#}")))?;
            drop(cancellations);
            let resources = Phase::bound("subject.resource_policies", binding);
            crate::resource_policy::dispatch_ready_resource_policies(
                &store,
                state.broker.as_ref(),
            )
            .map_err(|error| ShenkoError::other(format!("{error:#}")))?;
            drop(resources);
            let _interrupt = Phase::bound("subject.interrupt_policy", binding);
            crate::interrupt_policy::observe_and_propose(
                &store,
                state.broker.as_ref(),
                state.agent_id,
                crate::interrupt_policy::InterruptPolicyConfig::from_env(),
            )
            .map_err(|error| ShenkoError::other(format!("interrupt policy observation failed: {error:#}")))?;

            Ok(Some(receipt.commit_ref))
        }
        Err(ShenkoError::Protocol(error)) if error.code == "CONTROL_PROTOCOL_INVALID" => {
            // 仅局部候选 step 已标记 Committed。R0 使用 state.step 中原封不动的 ResultRecorded。
            replace_rejected_output(state, input, model_output.as_deref().unwrap_or(""), error, cancel, hooks_ref).await?;
            Ok(None)
        }
        Err(e) => {
            warn!(seq, err=%e, "S1 commit failed");
            Err(e)
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    // 只在当前 execute_step 封存决定前改变派生委派，保留已记录的模型结果。
    static S1_DELEGATION_FAULT: fn(&mut shenko_types::subject::DelegationIntent);
}

#[cfg(test)]
pub(super) async fn execute_step(
    seq: u64,
    events: &[InboxEvent],
    state: &mut SubjectLoopState,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Option<CommitRef>, ShenkoError> {
    let registry = state
        .hooks
        .clone()
        .or_else(|| state.plugin_context.try_service::<HookRegistry>().ok());
    let hooks = registry.as_ref().map(|registry| registry.snapshot());
    Box::pin(execute_step_with_hooks(seq, events, state, cancel, hooks.as_ref())).await
}

/// A protocol rejection is conclusive, unlike an unknown provider outcome.
/// R0 records it before another correction or a fresh input-selection boundary.
/// Neither path admits any part of the rejected decision.
async fn replace_rejected_output(
    state: &mut SubjectLoopState,
    mut input: FrozenStepInput,
    raw_output: &str,
    error: shenko_types::error::ProtocolError,
    cancel: &tokio_util::sync::CancellationToken,
    hooks_ref: Option<&HookSnapshot>,
) -> Result<(), ShenkoError> {
    use shenko_types::subject::{ControlOutputRejection, ControlOutputReplacement};
    let store = Arc::clone(&state.store);
    let mut retired = state.step.clone();
    let raw_ref = retired
        .model_result_ref
        .clone()
        .ok_or_else(|| ShenkoError::conflict("rejection missing recorded result"))?;
    let page_limit = state.attention_budget_for_hooks(hooks_ref).await.max_events_per_step;
    let correction = store.control_output_correction(&state.head, &retired, page_limit)?;
    let reselect = matches!(correction.replacement, ControlOutputReplacement::ReselectInput { .. });
    let replacement_id = EntityId::new();
    let rejection = ControlOutputRejection {
        schema_version: 3,
        supersedes_step_id: retired.step_id,
        replacement_step_id: replacement_id,
        request_id: retired
            .active_request_id
            .ok_or_else(|| ShenkoError::conflict("rejection missing request"))?,
        input_plan_ref: retired
            .input_plan_ref
            .clone()
            .ok_or_else(|| ShenkoError::conflict("rejection missing input plan"))?,
        model_result_ref: raw_ref.clone(),
        model_outcome_ref: retired
            .model_outcome_ref
            .clone()
            .ok_or_else(|| ShenkoError::conflict("rejection missing terminal outcome"))?,
        error,
        correction: Some(correction),
    };
    if !reselect {
        let parent_ref = retired.input_plan_ref.as_ref()
            .ok_or_else(|| ShenkoError::conflict("rejection missing original input seal"))?;
        let outcome = store.recorded_model_outcome(&retired)?;
        let observed = observed_input_tokens(&outcome, input.provider_binding.as_ref());
        let prepared = match prepare_corrected_context(state, CorrectionInput {
            parent_step_id: retired.step_id,
            parent_ref, parent_payload: &input.payload, parent_context: &input.context,
            contribution_tokens: input.contribution_tokens, observed_input_tokens: observed,
            raw_output, outcome: &outcome, rejection: &rejection,
        }) {
            Ok(Some(prepared)) => prepared,
            Ok(None) => {
                // Revisit durable interactive ingress while the owned worker is
                // still preparing. Dropping this wait never publishes its result
                // or loses ownership of the worker retained on state.
                tokio::select! {
                    _ = wait_for_context_preparer(state, cancel) => {},
                    _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {},
                }
                return Ok(());
            }
            Err(ShenkoError::ResnapshotRequired { reason }) => {
                tracing::debug!(%reason, "correction source changed; original result retained");
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        input.payload = prepared.0;
        input.context = prepared.1;
    }
    if cancel.is_cancelled() { return Ok(()); }
    let reason_ref = seal_step_object(
        &store,
        retired.step_no,
        &serde_json::to_vec(&rejection)?,
        "application/json",
        "control_rejections",
        "ControlOutputRejection",
        3,
    )?;
    let mut replacement = retired.clone();
    replacement.step_id = replacement_id;
    if reselect {
        // R0 has conclusive invalid output, not an in-flight effect. Opening
        // the selection boundary lets the ordinary S0 include fresh IM while
        // every old event/output/feedback remains durable and unacknowledged.
        replacement.state = SubjectStepState::Planned;
        replacement.input_plan_ref = None;
        replacement.context_revision = None;
    } else {
        input.step_id = replacement_id;
        input.request_id = EntityId::new();
        replacement.state = SubjectStepState::Preparing;
        replacement.input_plan_ref = Some(seal_input(&store, retired.step_no, &mut input)?);
        replacement.context_revision = Some(retired.context_revision
            .and_then(|revision| revision.checked_add(1))
            .ok_or_else(|| ShenkoError::conflict("correction context revision exhausted/missing"))?);
    }
    replacement.active_request_id = None;
    replacement.active_attempt_id = None;
    replacement.model_result_ref = None;
    replacement.model_outcome_ref = None;
    replacement.decision_ref = None;
    replacement.commit_ref = None;
    replacement.retry_reason_ref = Some(reason_ref.clone());
    replacement.record_revision = RecordRevision(0);
    retired.state = SubjectStepState::Retired;
    retired.retry_reason_ref = Some(reason_ref);
    retired.record_revision = RecordRevision(retired.record_revision.0 + 1);
    let receipt = match store.reject_output_and_replace_step(&retired, &state.head, &replacement, page_limit) {
        Ok(receipt) => receipt,
        Err(ShenkoError::ResnapshotRequired { reason }) => {
            tracing::debug!(%reason, "R0 CAS refused a moved correction observation; original result retained");
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    let (head, step) = store.load_subject(state.agent_id)?;
    state.head = head;
    state.step = step;
    if reselect {
        // The abandoned worker cannot publish after its input boundary ended.
        state.context_preparer.take();
    } else if let Some(registry) = &state.contribution_registry {
        let seal = state.step.input_plan_ref.as_ref().expect("correction S0 committed");
        if let Some(usage) = contribution_usage(&input, seal)? {
            registry.record_usage(usage).map_err(|error| ShenkoError::conflict(error.to_string()))?;
        }
    }
    warn!(step_id=%retired.step_id, replacement_step_id=%replacement_id,
        commit=%receipt.commit_ref, error=%rejection.error, reselect,
        "control result rejected; replacement boundary registered");
    Ok(())
}

fn reselect_inference(state: &mut SubjectLoopState, cause: InferenceReselection) -> Result<(), ShenkoError> {
    state.store.reselect_inference_input(&state.head, &state.step, cause)?;
    (state.head, state.step) = state.store.load_subject(state.agent_id)?;
    state.context_preparer.take();
    Ok(())
}

/// A refused input that the changed route cannot take as sealed is selected again.
fn reselect_unbindable(state: &mut SubjectLoopState, step: &SubjectStep, error: ShenkoError) -> Result<(), ShenkoError> {
    let attempt = step.active_request_id.map(|request| state.store.subject_request_attempt(request)).transpose()?.flatten();
    let refused = attempt.as_ref().and_then(|attempt| attempt.latest_terminal())
        .and_then(|terminal| terminal.outcome.pointer("/status/rejected/http_status")?.as_u64())
        .and_then(|status| u16::try_from(status).ok()).is_some_and(refusal_is_about_input);
    if !refused || !matches!(error, ShenkoError::Conflict(_)) { return Err(error); }
    reselect_inference(state, InferenceReselection::RejectedInput)
}

/// 本地观察只补充诊断，不能把 Unknown 改写为提供者的终局。
fn record_lost_observation(state: &mut SubjectLoopState, evidence: &str) -> Result<(), ShenkoError> {
    let request = state.step.active_request_id.ok_or_else(|| ShenkoError::conflict("missing retry request"))?;
    let reason = match state.store.broker_observation(&state.head.branch_id, request) {
        Ok(Some(message)) => format!("{message} ({evidence})"),
        Ok(None) => evidence.to_owned(),
        Err(error) => {
            tracing::warn!(%request, %error, "broker observation unavailable; retaining request evidence");
            evidence.to_owned()
        }
    };
    record_retry(state, InferenceRetryFact::DispatchLost { reason })
}

fn record_retry(state: &mut SubjectLoopState, fact: InferenceRetryFact) -> Result<(), ShenkoError> {
    let request_id = state
        .step
        .active_request_id
        .ok_or_else(|| ShenkoError::conflict("missing retry request"))?;
    let evidence = SubjectRetryEvidence { request_id, fact };
    let mut step = state.step.clone();
    step.retry_reason_ref = Some(seal_step_object(
        &state.store,
        step.step_no,
        &serde_json::to_vec(&evidence)?,
        "application/json",
        "retry_evidence",
        "subject_retry_evidence",
        1,
    )?);
    step.state = SubjectStepState::RetryPending;
    let expected = step.record_revision;
    step.record_revision = RecordRevision(expected.0 + 1);
    state.store.upsert_step(&step, &state.head, expected)?;
    state.step = step;
    Ok(())
}

/// 在恢复和实时回执中使用同一个输入替换边界，保留旧请求及其占用。
fn result_needs_new_input(
    state: &mut SubjectLoopState,
    input: &FrozenStepInput,
    result: &shenko_broker::request::InferenceResult,
) -> Result<bool, ShenkoError> {
    use shenko_broker::request::TerminationKind;
    let binding = input.provider_binding.as_ref().ok_or_else(|| ShenkoError::conflict("missing original binding"))?;
    if !result.effective.matches_seal(binding, &input.payload) {
        return Err(ShenkoError::conflict("inference recovery receipt differs from frozen input"));
    }
    let reason = match result.termination.kind {
        TerminationKind::Unknown => "the original inference outcome is unknown",
        TerminationKind::NeverDispatched if state.broker.as_ref().is_some_and(|broker|
            broker.binding() != binding && broker.for_binding(binding).is_err()) => "the frozen provider is no longer installed",
        _ => return Ok(false),
    };
    reselect_inference(state, InferenceReselection::Interrupted(reason))?;
    Ok(true)
}

/// Live delivery and restart interpret the same original receipt identically.
/// Only provider-terminal success may become model output; a rejection without
/// text is retry/refusal evidence, never an empty successful answer.
fn admit_model_result(
    state: &mut SubjectLoopState,
    input: &FrozenStepInput,
    result: &shenko_broker::request::InferenceResult,
    send_id: Option<EntityId>,
) -> Result<(), ShenkoError> {
    use shenko_broker::request::{InferenceStatus, TerminationKind};
    let binding = input.provider_binding.as_ref()
        .ok_or_else(|| ShenkoError::conflict("model result has no sealed binding"))?;
    if !result.effective.matches_seal(binding, &input.payload) {
        return Err(ShenkoError::Protocol(shenko_types::error::ProtocolError::new(
            "MODEL_PROVIDER_BINDING_MISMATCH",
            shenko_types::error::ErrorScope::Request,
            shenko_types::error::RetryStrategy::NewRevision,
        )));
    }
    // Restore observations against the receipt's own selected send, not a
    // later quota admission for the same sealed step.
    if let Some(send_id) = send_id {
        observe_quota_response(&state.store, binding, result, result.request_id, send_id);
        release_unsent_quota(&state.store, result, send_id);
    }
    match result.status {
        InferenceStatus::QueuedCapacityWait => {
            record_retry(state, InferenceRetryFact::NeverDispatched)?;
            return Err(ShenkoError::other("broker capacity rejection; never_dispatched persisted"));
        }
        InferenceStatus::Rejected {
            http_status: status @ (429 | 502 | 503 | 504),
        } => {
            record_retry(state, InferenceRetryFact::ProviderRejected { http_status: status })?;
            return Err(ShenkoError::other(
                "provider rejection persisted; same frozen request may resume",
            ));
        }
        InferenceStatus::Rejected { http_status } if refusal_is_about_input(http_status) => {
            record_retry(
                state,
                InferenceRetryFact::DispatchLost {
                    reason: format!("provider rejected request with HTTP {http_status}; reconcile after fixing provider/context limits"),
                },
            )?;
            return Err(ShenkoError::Protocol(shenko_types::error::ProtocolError::new(
                "PROVIDER_REJECTED", shenko_types::error::ErrorScope::Request,
                shenko_types::error::RetryStrategy::NewRevision,
            ).with_details(serde_json::json!({"http_status": http_status}))));
        }
        InferenceStatus::Rejected { http_status } => {
            // Without a retry fact this receipt would answer every later
            // resume, even after the credential or the route was repaired.
            record_retry(state, InferenceRetryFact::ProviderRejected { http_status })?;
            return Err(ShenkoError::Protocol(shenko_types::error::ProtocolError::new(
                "PROVIDER_REJECTED", shenko_types::error::ErrorScope::Request,
                shenko_types::error::RetryStrategy::NewRevision,
            ).with_details(serde_json::json!({"http_status":http_status}))));
        }
        InferenceStatus::InvalidRequest { code } => {
            // The same sealed input would be refused again.
            reselect_inference(state, InferenceReselection::Interrupted("the frozen request is not valid for its provider"))?;
            return Err(ShenkoError::Protocol(shenko_types::error::ProtocolError::new(
                code.as_str(), shenko_types::error::ErrorScope::Request,
                shenko_types::error::RetryStrategy::NewRevision,
            )));
        }
        InferenceStatus::Unavailable | InferenceStatus::Failed
            if result.termination.kind == TerminationKind::NeverDispatched =>
        {
            record_retry(state, InferenceRetryFact::NeverDispatched)?;
            return Err(ShenkoError::other("MODEL_PROVIDER_UNAVAILABLE: no provider was dispatched"));
        }
        InferenceStatus::Success if result.termination.kind == TerminationKind::ProviderTerminal => {}
        InferenceStatus::Success => {
            return Err(ShenkoError::conflict("successful model result lacks provider terminal evidence"));
        }
        InferenceStatus::Failed if result.termination.kind == TerminationKind::Unknown => {
            // 本地观察已结束，远端结果仍未知；保留原始观察证据，恢复时重新核对该请求的回执。
            let evidence = result.unknown_outcome_evidence();
            record_lost_observation(state, &evidence)?;
            return Err(ShenkoError::other(format!(
                "model outcome unknown ({evidence}); this step's output is not applied and its inputs stay pending until the original dispatch is reconciled"
            )));
        }
        // Recovery reads a cancellation before the send as its own retry fact.
        InferenceStatus::Cancelled if result.termination.kind == TerminationKind::NeverDispatched => {
            return Err(ShenkoError::other("the request was cancelled before it was sent"));
        }
        _ => {
            // The request ended and has no usable result. Its receipt and its
            // quota debt stay; asking it again would give the same answer.
            reselect_inference(state, InferenceReselection::Interrupted("the original request ended without a usable result"))?;
            return Err(ShenkoError::other("the original request ended without a usable result; its inputs are selected again"));
        }
    }
    if let Some(send_id) = send_id {
        settle_quota_terminal(&state.store, result, result.request_id, send_id);
    }
    Ok(())
}

/// One projection for both live admission and restart. The existing frozen
/// request, not a second copy of the preparer's plan, owns these identities.
fn contribution_usage(
    input: &FrozenStepInput,
    seal: &ObjectRef,
) -> Result<Option<shenko_context_policy::ContributionUsage>, ShenkoError> {
    // Records sealed before the cutover spell the sourced-content
    // kind `fact`. The sealed bytes stay exactly as they were; this reader
    // migrates its own parsed copy through the one named migration.
    let read = |value: &serde_json::Value| {
        let mut value = value.clone();
        shenko_types::plugin_runtime::migrate_legacy_contribution_kinds(&mut value);
        value
    };
    let sent: Vec<shenko_context_policy::ContextContribution> = input.contributions.iter()
        .map(|value| serde::Deserialize::deserialize(read(value)))
        .collect::<Result<_, _>>()?;
    let omitted: Vec<shenko_context_policy::ContributionOmission> = input.contribution_omissions.iter()
        .map(|value| serde::Deserialize::deserialize(read(value)))
        .collect::<Result<_, _>>()?;
    let total = sent.iter().try_fold(0u64, |total, item| total.checked_add(item.tokens));
    if total != Some(input.contribution_tokens)
        || sent.iter().any(|item| item.scope.scope_id != input.context.source.scope_id || item.scope.task_id.is_some())
    {
        return Err(ShenkoError::conflict("sealed contribution scope/token evidence mismatch"));
    }
    if sent.is_empty() && omitted.is_empty() { return Ok(None); }
    Ok(Some(shenko_context_policy::ContributionUsage {
        request_id: input.request_id,
        request_revision: input.step_no,
        input_revision: input.context.source.scope_id.to_string(),
        seal_digest: seal.digest.clone(),
        sent, omitted, total_tokens: input.contribution_tokens,
    }))
}

/// A rejected S0 owns no consumption. Once Store accepts the step, adopting
/// its in-memory state precedes projection so a projection error cannot make
/// the caller treat a durable preparation as a fresh Planned step.
fn commit_s0(
    state: &mut SubjectLoopState,
    step: SubjectStep,
    input: &FrozenStepInput,
) -> Result<(), ShenkoError> {
    let seal = step.input_plan_ref.as_ref()
        .ok_or_else(|| ShenkoError::conflict("S0 contribution projection requires a sealed input"))?;
    let usage = contribution_usage(input, seal)?;
    state.store.upsert_step(&step, &state.head, state.step.record_revision)?;
    state.step = step;
    if let (Some(registry), Some(usage)) = (&state.contribution_registry, usage) {
        registry.record_usage(usage).map_err(|error| ShenkoError::conflict(error.to_string()))?;
    }
    Ok(())
}

/// Seal the exact leased hook graph this step dispatches under. The binding
/// comes from the captured snapshot, so a registry swap cannot change the
/// sealed identity. An absent hook runtime is a typed refusal: an empty
/// graph would pretend that hooks ran.
fn seal_hook_graph(
    store: &shenko_store::store::Store,
    seq: u64,
    hooks: Option<&HookSnapshot>,
) -> Result<ObjectRef, ShenkoError> {
    let hooks = hooks.ok_or_else(|| {
        ShenkoError::other(
            "HOOK_RUNTIME_UNAVAILABLE: the subject cannot seal a step without a hook graph; no dispatch is admitted",
        )
    })?;
    let binding = hooks.binding();
    seal_step_object(
        store,
        seq,
        &serde_json::to_vec(&binding)?,
        "application/json",
        "hook_graphs",
        "HookGraphBinding",
        1,
    )
}

/// Seal the terminal model evidence of this step and move it to
/// `ResultRecorded`. The sealed text, the sealed outcome and the step
/// transition commit before any S1 decision exists, so a crash here leaves a
/// resumable step instead of a lost result.
fn record_model_evidence(
    store: &shenko_store::store::Store,
    step: &mut SubjectStep,
    head: &SubjectBranchHead,
    seq: u64,
    request_id: EntityId,
    result: &shenko_broker::request::InferenceResult,
) -> Result<(String, String), ShenkoError> {
    let response = result
        .response
        .as_ref()
        .ok_or_else(|| ShenkoError::other("successful model result missing response"))?;
    // Only visible content is executable subject output. Native reasoning is
    // retained in raw_response as evidence, but must never authorize actions:
    // a thought that mentions [reply:...] is not a reply control.
    let output = response.content.clone();
    step.model_result_ref = Some(seal_step_object(
        store,
        seq,
        output.as_bytes(),
        "text/plain",
        "model_results",
        "text",
        1,
    )?);
    let native = step.input_plan_ref.as_ref().is_some_and(|plan| plan.codec.name == "subject_step_input" && plan.codec.major >= 17);
    let outcome = shenko_types::subject::SubjectModelOutcome {
        schema_version: if native { 3 } else { 2 },
        tool_calls: if native { response.tool_calls.clone() } else { Vec::new() },
        request_id,
        result_ref: step.model_result_ref.clone().unwrap(),
        stop_reason: response.stop_reason.clone(),
        raw_response: response.raw_response.clone(),
        usage: response
            .usage
            .as_ref()
            .map(serde_json::to_value)
            .transpose()?,
    };
    step.model_outcome_ref = Some(seal_step_object(
        store,
        seq,
        &serde_json::to_vec(&outcome)?,
        "application/json",
        "model_outcomes",
        "SubjectModelOutcome",
        outcome.schema_version,
    )?);
    step.state = SubjectStepState::ResultRecorded;
    let expected = step.record_revision;
    step.record_revision = RecordRevision(expected.0 + 1);
    store.upsert_step(step, head, expected)?;
    Ok((output, response.stop_reason.clone()))
}

/// What a resumed `AwaitingModel` step found in its own durable receipts.
enum AwaitingRecovery {
    /// The terminal evidence of this step's own request already exists: the
    /// result is adopted. No new send happens.
    Adopted { output: String, stop_reason: String },
    /// A positive retry fact was committed. The next invocation uses the
    /// legal RetryPending transition and a new request identity; unknown
    /// dispatched debt is never released by that transition.
    RetryRecorded,
}

/// Consult the durable receipts of this step's own attempts. The terminal
/// evidence decides; nothing here starts a second send.
fn recover_awaiting_model(
    state: &mut SubjectLoopState,
    step: &mut SubjectStep,
    input: &FrozenStepInput,
) -> Result<AwaitingRecovery, ShenkoError> {
    let store = Arc::clone(&state.store);
    let attempts = store.subject_request_attempts_for_step(state.agent_id, step.step_id)?;
    let request_id = step.active_request_id
        .ok_or_else(|| ShenkoError::conflict("awaiting step has no active request"))?;
    let attempt = attempts.iter().find(|attempt| attempt.request_id == request_id)
        .ok_or_else(|| ShenkoError::conflict("awaiting request has no durable attempt"))?;
    // Older rejected attempts must not override a later active request. Read
    // the exact original receipt of the currently awaited identity only.
    if attempt.state == SubjectRequestState::Terminal {
        let Some(result) = crate::subject_receipt::read_terminal_result(&store, attempt)
            .map_err(|error| ShenkoError::storage(format!("{error:#}")))?
        else {
            return Err(ShenkoError::conflict("terminal request has no sealed result"));
        };
        // A broker that stopped before the send boundary seals `cancelled`
        // with never_dispatched evidence. That is the same proof as an
        // Armed-only row, so it gets the same retry under a new identity.
        if result.status == shenko_broker::request::InferenceStatus::Cancelled
            && result.termination.kind == shenko_broker::request::TerminationKind::NeverDispatched
        {
            if let Some(send_id) = attempt.send_id { release_unsent_quota(&store, &result, send_id); }
            record_retry(state, InferenceRetryFact::NeverDispatched)?;
            return Ok(AwaitingRecovery::RetryRecorded);
        }
        if result.termination.kind != shenko_broker::request::TerminationKind::Unknown {
            admit_model_result(state, input, &result, attempt.send_id)?;
            let (output, stop_reason) = record_model_evidence(
                &store, step, &state.head, step.step_no, request_id, &result,
            )?;
            state.step = step.clone();
            return Ok(AwaitingRecovery::Adopted { output, stop_reason });
        }
        record_lost_observation(state, &result.unknown_outcome_evidence())?;
        return Ok(AwaitingRecovery::RetryRecorded);
    }
    // Only an Armed row proves the dispatch boundary never passed. Terminal
    // records carrying Unknown remain uncertain, just like Dispatched rows.
    if attempt.state != SubjectRequestState::Armed {
        // The outcome is unknown. The spent send stays armed and unsettled,
        // and the next attempt gets a NEW request identity.
        record_lost_observation(state, "the original request left the process without terminal evidence")?;
        return Ok(AwaitingRecovery::RetryRecorded);
    }
    // The request provably never dispatched: the send boundary never
    // passed. Persist that fact through the existing legal retry transition;
    // do not attempt AwaitingModel -> AwaitingModel or reuse the old identity.
    record_retry(state, InferenceRetryFact::NeverDispatched)?;
    Ok(AwaitingRecovery::RetryRecorded)
}

fn incomplete_model_result_error(
    stop_reason: &str,
    max_tokens: Option<u64>,
) -> shenko_types::error::ProtocolError {
    let reason = if matches!(stop_reason, "length" | "max_tokens") {
        if max_tokens.is_some() {
            "output (including reasoning) reached max_tokens ceiling before completion; keep reasoning concise and split multi-step work across turns"
        } else {
            "output (including reasoning) reached backend context/output limit before completion; keep reasoning concise and split multi-step work across turns"
        }
    } else {
        "partial/refused/unknown result is not an action decision"
    };
    shenko_types::error::ProtocolError::new(
        "MODEL_RESULT_INCOMPLETE",
        shenko_types::error::ErrorScope::Request,
        shenko_types::error::RetryStrategy::NewRevision,
    )
    .with_details(serde_json::json!({
        "stop_reason": stop_reason,
        "max_tokens": max_tokens,
        "reason": reason,
    }))
}

#[cfg(test)]
#[path = "recovery_tests.rs"]
mod recovery_tests;

#[cfg(test)]
#[path = "frame_tests.rs"]
mod frame_tests;

#[cfg(test)]
mod output_budget_tests {
    use super::*;

    #[test]
    fn incomplete_length_diagnostic_reports_max_tokens_and_reasoning_ceiling() {
        assert_eq!(DEFAULT_MAX_OUTPUT_TOKENS, 8192);
        let length_err = incomplete_model_result_error("length", Some(DEFAULT_MAX_OUTPUT_TOKENS));
        assert_eq!(length_err.code, "MODEL_RESULT_INCOMPLETE");
        assert_eq!(length_err.details["stop_reason"], "length");
        assert_eq!(length_err.details["max_tokens"], 8192);
        assert!(
            length_err.details["reason"]
                .as_str()
                .is_some_and(|r| r.contains("reasoning") && r.contains("max_tokens"))
        );

        let unbounded_err = incomplete_model_result_error("length", None);
        assert!(unbounded_err.details["max_tokens"].is_null());
        assert!(
            unbounded_err.details["reason"]
                .as_str()
                .is_some_and(|r| r.contains("backend context/output limit"))
        );

        let other_err = incomplete_model_result_error("content_filter", Some(8192));
        assert_eq!(other_err.details["stop_reason"], "content_filter");
        assert_eq!(
            other_err.details["reason"],
            "partial/refused/unknown result is not an action decision"
        );
    }

    #[test]
    fn dispositions_for_events_sets_review_after_only_on_auto_deferred() {
        let e1 = InboxEvent {
            event_id: EntityId::new(),
            kind: shenko_types::inbox::InboxEventKind::Message,
            payload: serde_json::json!({"text": "a"}),
            source: "napcat".into(),
            created_at: chrono::Utc::now(),
        };
        let e2 = InboxEvent { event_id: EntityId::new(), ..e1.clone() };
        let mut authored = std::collections::HashMap::new();
        authored.insert(
            e2.event_id,
            EventDisposition {
                event_id: e2.event_id,
                disposition: Disposition::Acknowledged,
                reason: None,
                priority: None,
                review_after: None,
            },
        );
        let review_at = chrono::Utc::now() + chrono::Duration::seconds(20);
        let out = dispositions_for_events(
            &[e1.clone(), e2.clone()],
            &mut authored,
            Some(review_at),
            |_| false,
            &std::collections::HashMap::new(),
        );
        let auto = out.iter().find(|d| d.event_id == e1.event_id).unwrap();
        let explicit = out.iter().find(|d| d.event_id == e2.event_id).unwrap();
        assert_eq!(auto.disposition, Disposition::Deferred);
        assert_eq!(auto.review_after, Some(review_at));
        assert_eq!(explicit.disposition, Disposition::Acknowledged);
        assert_eq!(explicit.review_after, None);
    }
}

/// The retry policy of `commit_s1_snapshot_retry`: only the exact transient
/// seal-window conflict is retried, and only a bounded number of times.
#[cfg(test)]
mod s1_snapshot_retry_tests {
    use super::*;
    use shenko_types::ids::{BranchId, ControllerEpoch, RuntimeGeneration};
    use std::sync::atomic::{AtomicU32, Ordering};

    fn step() -> SubjectStep {
        SubjectStep {
            step_id: EntityId::new(),
            branch_id: BranchId(EntityId::new().0),
            step_no: 1,
            expected_parent_commit: CommitRef::new(EntityId::new(), LedgerSeq(0)),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("s1-snapshot-retry-test".into()),
            state: SubjectStepState::ResultRecorded,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_the_exact_seal_window_conflict_is_retried() {
        let cancel = tokio_util::sync::CancellationToken::new();
        let step = step();

        // Any other conflict fails immediately: one attempt, its own error.
        let calls = AtomicU32::new(0);
        let outcome: Result<Option<u32>, ShenkoError> = commit_s1_snapshot_retry(
            &|_: &SubjectStep| -> Result<u32, ShenkoError> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(ShenkoError::conflict("stale/inactive branch head or controller"))
            },
            &step,
            1,
            &cancel,
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1, "a conflict that is not the transient one is not retried");
        assert!(matches!(outcome, Err(ShenkoError::Conflict(ref message))
            if message.as_str() == "stale/inactive branch head or controller"));

        // The exact conflict is retried up to the limit, then returned as is.
        let calls = AtomicU32::new(0);
        let outcome: Result<Option<u32>, ShenkoError> = commit_s1_snapshot_retry(
            &|_: &SubjectStep| -> Result<u32, ShenkoError> {
                calls.fetch_add(1, Ordering::SeqCst);
                Err(shenko_store::s1_snapshot_conflict())
            },
            &step,
            1,
            &cancel,
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), S1_SNAPSHOT_RETRY_LIMIT);
        assert!(matches!(outcome, Err(error) if shenko_store::is_s1_snapshot_conflict(&error)));

        // Two transient conflicts, then the same step commits.
        let calls = AtomicU32::new(0);
        let outcome: Result<Option<u32>, ShenkoError> = commit_s1_snapshot_retry(
            &|_: &SubjectStep| -> Result<u32, ShenkoError> {
                let ordinal = calls.fetch_add(1, Ordering::SeqCst);
                if ordinal < 2 { Err(shenko_store::s1_snapshot_conflict()) } else { Ok(ordinal) }
            },
            &step,
            1,
            &cancel,
        )
        .await;
        assert_eq!(outcome.ok().flatten(), Some(2));
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
