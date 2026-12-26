//! Installed cognition capability decisions published through the kernel hook graph.

use std::borrow::Cow;
use std::convert::Infallible;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use cordis_core::{Context, Plugin};
use shenko_kernel::hooks::{
    HOOK_SCHEMA_VERSION, HookEntry, HookFailurePolicy, HookHandler, HookMode, HookPayload,
    HookPointContract, HookPointId, HookRegistry, HookResult, HookSpec, STANDARD_HOOK_POINT_MAJOR,
    STANDARD_HOOK_TIMEOUT_MS, TransformMerge,
};
use shenko_types::cognition::{
    CAP_ATTENTION_POLICY, CAP_CHILD_ROLE_FRAME, CAP_IDLE_PERCEPTION, CAP_SUBJECT_CONSTITUTION,
    CAP_SUBJECT_FRAME, CapabilityCandidate, CapabilityDecision, ConstitutionDecision,
};
use shenko_types::ids::EntityId;
use shenko_types::object::{ArtifactRef, Digest, SchemaRef, VersionedRef};

use crate::cognition::{CapabilityUnit, CognitionCatalog};

const PLUGIN_ID_NAMESPACE: &str = "shenko.awareness.cognition-hooks/v1";

struct CapabilityHook {
    catalog: Arc<CognitionCatalog>,
    capability: &'static str,
}

#[async_trait]
impl HookHandler for CapabilityHook {
    async fn handle(&self, _payload: &HookPayload) -> Result<HookResult> {
        let decision = match self.catalog.capability_unit(self.capability)? {
            CapabilityUnit::Installed {
                unit_id,
                revision,
                body,
            } => CapabilityDecision::Installed {
                unit_id,
                revision,
                body,
            },
            CapabilityUnit::Absent => CapabilityDecision::Absent,
            CapabilityUnit::Ambiguous { candidates } => CapabilityDecision::Ambiguous {
                candidates: candidates
                    .into_iter()
                    .map(|candidate| CapabilityCandidate {
                        unit_id: candidate.unit_id,
                        revision: candidate.revision,
                    })
                    .collect(),
            },
        };
        Ok(HookResult::Decide {
            value: serde_json::to_value(decision)?,
        })
    }
}

struct ConstitutionHook {
    catalog: Arc<CognitionCatalog>,
}

#[async_trait]
impl HookHandler for ConstitutionHook {
    async fn handle(&self, _payload: &HookPayload) -> Result<HookResult> {
        let chapters = self.catalog.constitution_chapters()?;
        let decision = if chapters.is_empty() {
            ConstitutionDecision::Absent
        } else {
            ConstitutionDecision::Installed { chapters }
        };
        Ok(HookResult::Decide {
            value: serde_json::to_value(decision)?,
        })
    }
}

fn constitution_hook_entry(catalog: Arc<CognitionCatalog>) -> HookEntry {
    let artifact_digest =
        Digest::blake3(format!("{PLUGIN_ID_NAMESPACE}/{CAP_SUBJECT_CONSTITUTION}").as_bytes());
    HookEntry::new(
        HookSpec {
            hook_id: EntityId::derived(PLUGIN_ID_NAMESPACE, CAP_SUBJECT_CONSTITUTION.as_bytes()),
            plugin_id: EntityId::derived(PLUGIN_ID_NAMESPACE, b"plugin"),
            point: HookPointId::SUBJECT_CONSTITUTION,
            name: CAP_SUBJECT_CONSTITUTION.into(),
            schema_version: HOOK_SCHEMA_VERSION,
            point_major: STANDARD_HOOK_POINT_MAJOR,
            implementation: VersionedRef {
                artifact: ArtifactRef {
                    digest: artifact_digest.clone(),
                    locator: format!("awareness:{CAP_SUBJECT_CONSTITUTION}"),
                },
                symbol: "cognition_hooks::ConstitutionHook::handle".into(),
                schema: SchemaRef {
                    name: "cognition-capability-decision".into(),
                    major: 1,
                    digest: artifact_digest,
                },
            },
            before: Vec::new(),
            after: Vec::new(),
            requires: Vec::new(),
            possible_model_call: false,
            deterministic: true,
        },
        Arc::new(ConstitutionHook { catalog }),
    )
}

fn point_contract(point: HookPointId) -> HookPointContract {
    let input_digest = Digest::blake3(b"cognition-capability-input/v1");
    let output_digest = Digest::blake3(b"cognition-capability-decision/v1");
    HookPointContract {
        point,
        major: STANDARD_HOOK_POINT_MAJOR,
        mode: HookMode::Decide,
        writable_paths: Vec::new(),
        writable_slots: Vec::new(),
        transform_merge: TransformMerge::PatchFields,
        timeout_ms: STANDARD_HOOK_TIMEOUT_MS,
        failure: HookFailurePolicy::ReportAndContinue,
        input: SchemaRef {
            name: "cognition-capability-input".into(),
            major: 1,
            digest: input_digest,
        },
        output: SchemaRef {
            name: "cognition-capability-decision".into(),
            major: 1,
            digest: output_digest,
        },
    }
}

fn hook_entry(
    catalog: Arc<CognitionCatalog>,
    point: HookPointId,
    capability: &'static str,
) -> HookEntry {
    let artifact_digest = Digest::blake3(format!("{PLUGIN_ID_NAMESPACE}/{capability}").as_bytes());
    HookEntry::new(
        HookSpec {
            hook_id: EntityId::derived(PLUGIN_ID_NAMESPACE, capability.as_bytes()),
            plugin_id: EntityId::derived(PLUGIN_ID_NAMESPACE, b"plugin"),
            point,
            name: capability.into(),
            schema_version: HOOK_SCHEMA_VERSION,
            point_major: STANDARD_HOOK_POINT_MAJOR,
            implementation: VersionedRef {
                artifact: ArtifactRef {
                    digest: artifact_digest.clone(),
                    locator: format!("awareness:{capability}"),
                },
                symbol: "cognition_hooks::CapabilityHook::handle".into(),
                schema: SchemaRef {
                    name: "cognition-capability-decision".into(),
                    major: 1,
                    digest: artifact_digest,
                },
            },
            before: Vec::new(),
            after: Vec::new(),
            requires: Vec::new(),
            possible_model_call: false,
            deterministic: true,
        },
        Arc::new(CapabilityHook {
            catalog,
            capability,
        }),
    )
}

/// Publishes the four installed-capability decisions and withdraws exactly its
/// own handlers when the plugin fiber is disposed.
pub struct CognitionHookPlugin;

impl Plugin for CognitionHookPlugin {
    type Config = Arc<CognitionCatalog>;
    type Input = Arc<CognitionCatalog>;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("cognition-capability-hooks")
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let registry = ctx
            .try_service::<HookRegistry>()
            .map_err(std::io::Error::other)?;
        for point in [
            HookPointId::SUBJECT_ROLE_FRAME,
            HookPointId::SUBJECT_CONSTITUTION,
            HookPointId::SUBJECT_IDLE_PERCEPTION,
            HookPointId::SUBJECT_ATTENTION_POLICY,
            HookPointId::CHILD_ROLE_FRAME,
        ] {
            registry
                .declare_point(point_contract(point))
                .map_err(std::io::Error::other)?;
        }
        let publication = registry
            .install_generation(vec![
                hook_entry(
                    Arc::clone(input),
                    HookPointId::SUBJECT_ROLE_FRAME,
                    CAP_SUBJECT_FRAME,
                ),
                constitution_hook_entry(Arc::clone(input)),
                hook_entry(
                    Arc::clone(input),
                    HookPointId::SUBJECT_IDLE_PERCEPTION,
                    CAP_IDLE_PERCEPTION,
                ),
                hook_entry(
                    Arc::clone(input),
                    HookPointId::SUBJECT_ATTENTION_POLICY,
                    CAP_ATTENTION_POLICY,
                ),
                hook_entry(
                    Arc::clone(input),
                    HookPointId::CHILD_ROLE_FRAME,
                    CAP_CHILD_ROLE_FRAME,
                ),
            ])
            .map_err(std::io::Error::other)?;
        ctx.effect_sync(move || {
            let _ = registry.withdraw_generation(&publication);
        })
        .map_err(std::io::Error::other)?;
        Ok(())
    }
}
