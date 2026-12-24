//! Durable capability-gap and plugin-learning contracts (SPEC R075/R096).

use crate::ids::EntityId;
use crate::object::{Digest, ObjectRef};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub const CAPABILITY_GAP_SCHEMA_VERSION: u32 = 1;
pub const PLUGIN_GUIDE_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityGapState {
    Open,
    Planned,
    Building,
    Verifying,
    Resolved,
    Abandoned,
}

impl CapabilityGapState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Planned => "planned",
            Self::Building => "building",
            Self::Verifying => "verifying",
            Self::Resolved => "resolved",
            Self::Abandoned => "abandoned",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityGrowthRoute {
    ReadDocumentation,
    ConfigureInstalled,
    InstallExisting,
    ComposeExisting,
    BuildWasi,
    AddCompanion,
    PortWasi,
    RemoteRuntime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CapabilityReference {
    pub kind: String,
    pub version: String,
    pub artifact_digest: Option<Digest>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityAttemptOutcome {
    Succeeded,
    Failed,
    Inconclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityGapAttempt {
    pub route: CapabilityGrowthRoute,
    pub summary: String,
    pub evidence_refs: Vec<ObjectRef>,
    pub outcome: CapabilityAttemptOutcome,
}

/// One observable capability gap. The record keeps the original blocking
/// goal and success criteria so installing a candidate cannot masquerade as
/// solving the task that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityGapRecord {
    pub schema_version: u32,
    pub gap_id: EntityId,
    pub agent_id: EntityId,
    pub original_goal: String,
    pub desired_capability: String,
    pub current_capabilities: Vec<CapabilityReference>,
    pub evidence_refs: Vec<ObjectRef>,
    pub missing_information: Vec<String>,
    pub failure_mode: String,
    pub affected_task_ids: Vec<EntityId>,
    pub attempts: Vec<CapabilityGapAttempt>,
    pub success_criteria: Vec<String>,
    pub state: CapabilityGapState,
    pub route: Option<CapabilityGrowthRoute>,
    /// The agent's chosen route when it already has evidence. The default
    /// policy uses this before falling back to missing-information/composition.
    pub preferred_route: Option<CapabilityGrowthRoute>,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl CapabilityGapRecord {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != CAPABILITY_GAP_SCHEMA_VERSION {
            return Err("unsupported capability gap schema");
        }
        if self.gap_id == EntityId::nil() || self.agent_id == EntityId::nil() {
            return Err("capability gap requires stable gap and agent identities");
        }
        if self.original_goal.trim().is_empty()
            || self.desired_capability.trim().is_empty()
            || self.failure_mode.trim().is_empty()
            || self.success_criteria.is_empty()
        {
            return Err(
                "capability gap requires goal, desired capability, failure mode and success criteria",
            );
        }
        if self.attempts.len() > 64 || self.current_capabilities.len() > 128 {
            return Err("capability gap history exceeds its bound");
        }
        Ok(())
    }
}

/// A replaceable policy's executable plan. It names a route and prerequisites;
/// it never claims the route has already been executed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CapabilityGrowthPlan {
    pub gap_id: EntityId,
    pub route: CapabilityGrowthRoute,
    pub rationale: String,
    pub prerequisites: Vec<String>,
    pub success_criteria: Vec<String>,
}

/// Version-bound teaching material. The artifact digest prevents a guide for
/// one binary from being presented as documentation for another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginGuideRecord {
    pub schema_version: u32,
    pub guide_id: EntityId,
    pub agent_id: EntityId,
    pub plugin_kind: String,
    pub definition_version: u32,
    pub artifact_digest: Digest,
    pub title: String,
    pub purpose: String,
    pub use_when: Vec<String>,
    pub not_when: Vec<String>,
    pub examples: Vec<String>,
    pub limitations: Vec<String>,
    pub recovery: Vec<String>,
    pub verification_scope: serde_json::Value,
    pub source_refs: Vec<ObjectRef>,
    pub revision: u64,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl PluginGuideRecord {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.schema_version != PLUGIN_GUIDE_SCHEMA_VERSION {
            return Err("unsupported plugin guide schema");
        }
        if self.guide_id == EntityId::nil()
            || self.agent_id == EntityId::nil()
            || self.plugin_kind.trim().is_empty()
            || self.title.trim().is_empty()
            || self.purpose.trim().is_empty()
        {
            return Err("plugin guide requires identity, plugin kind, title and purpose");
        }
        if self.use_when.len() > 64
            || self.not_when.len() > 64
            || self.examples.len() > 64
            || self.limitations.len() > 64
            || self.recovery.len() > 64
        {
            return Err("plugin guide section exceeds its bound");
        }
        Ok(())
    }
}
