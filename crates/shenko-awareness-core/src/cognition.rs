//! Installable cognition units.
//!
//! Perception, awareness, Skill and code are one kind of installable unit.
//! They share one installation authority: the Node's unit store. This module
//! owns what a unit *contains* — the minimal package form, its capability
//! card, its provenance and its learning record — and projects the durable
//! installation facts into the short index the model reads.
//!
//! There is no second registry. [`CognitionCatalog`] is a read model over the
//! Node's units; every write goes back through the Node, so version, enable
//! state, dependencies, supersession and adoption have exactly one owner.
//!
//! What the catalog deliberately does not do: it never decides which unit is
//! relevant to a message. A symptom names a symptom, not the concept that
//! would explain it, so a keyword gate hides exactly the perspective that was
//! meant to help. The model receives the short cards and reads the body of
//! the unit it actually wants, at the exact version it read.

use std::borrow::Cow;
use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, ensure};
use chrono::{DateTime, Utc};
use cordis_core::{Context, Plugin, Service};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_node::{
    AdoptionDecision, AdoptionEvidence, AdoptionMethod, Applicability, DependencySpec, Node,
    UnitDescriptor, UnitExport, UnitKind, UnitPackage, UnitRequest, UNIT_SCHEMA,
};
use shenko_kernel::services::CognitionProjectionHandle;
use shenko_types::cognition::{
    CAP_ATTENTION_POLICY, CAP_CHILD_ROLE_FRAME, CAP_COGNITION_DISCLOSURE_PINNED,
    CAP_IDLE_PERCEPTION, CAP_SUBJECT_CONSTITUTION, CAP_SUBJECT_CONSTITUTION_PINNED,
    CAP_SUBJECT_FRAME, CapabilityCandidate, CognitionAdoptionProjection, CognitionCall,
    CognitionDependencyProjection, CognitionMetapackageProjection, CognitionProjection,
    ConstitutionChapter, LIST_TOOL, READ_TOOL, TOOL_VERSION,
};
use shenko_types::object::Digest;

use crate::perception::{
    PerceptionBinding, PerceptionRegistry, PerceptionStatus,
};

/// Maximum bytes of one capability card.
pub const MAX_CARD_BYTES: usize = 512;
/// Maximum bytes of the disclosed index of every installed cognition unit.
pub const MAX_INDEX_BYTES: usize = 4096;
/// Maximum number of cards one discovery page carries.
pub const MAX_PAGE_CARDS: usize = 32;
/// Maximum bytes of one unit body returned by an exact-version read.
pub const MAX_BODY_BYTES: usize = 16 * 1024;
/// Maximum bytes of one authored package entry.
pub const MAX_ENTRY_BYTES: usize = 64 * 1024;

// ------------------------------------------------------------- metadata ---

/// The state a cognition unit is offered in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CognitionState {
    /// Installed, current and enabled.
    Enabled,
    /// Installed, current but switched off.
    Disabled,
    /// Installed and recorded, but not yet judged good enough to offer.
    Candidate,
    /// Installed, enabled and backed by a measurement this installation ran
    /// itself. An enabled unit without such a measurement stays `Enabled`:
    /// being switched on is not being measured.
    Adopted,
    /// Judged and kept out of use; the reason and the evidence stay attached.
    Rejected,
    /// Kept as history but no longer offered.
    Retired,
    /// Replaced by a later version.
    Superseded,
}

impl CognitionState {
    pub fn as_str(&self) -> &'static str {
        match self {
            CognitionState::Enabled => "enabled",
            CognitionState::Disabled => "disabled",
            CognitionState::Candidate => "candidate",
            CognitionState::Adopted => "adopted",
            CognitionState::Rejected => "rejected",
            CognitionState::Retired => "retired",
            CognitionState::Superseded => "superseded",
        }
    }
}

/// Where a learned unit came from.
///
/// The reference names an actual observation. The kernel records the claim and
/// whether it could confirm it; it never decides what the observation means.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct LearningRecord {
    /// The kind of the observation: `inbox_event`, `cas_object`, `tool_result`,
    /// `session_event`, `external_text`.
    pub source_kind: String,
    /// The reference of that observation.
    pub source_ref: String,
    /// The digest of the observed bytes, when the source has one.
    pub source_digest: Option<String>,
    /// Whether the kernel could confirm the reference against a real fact.
    pub source_verified: bool,
    /// How the reference was confirmed: `store_cas` for a sealed object in
    /// this installation's content store, `node_observation` for a
    /// measurement this installation registered, `claimed` when nothing could
    /// confirm it. A claimed source keeps the unit a candidate.
    pub verified_by: String,
    /// When the unit was written down.
    pub learned_at: String,
    /// The learning state: `candidate` until the subject judges it.
    pub state: String,
}

/// One version a cognition unit declares it replaces.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SupersedesRef {
    pub revision: String,
    pub artifact_digest: String,
    pub reason: Option<String>,
}

/// How one version was judged on this installation.
///
/// The record is this installation's attitude towards one immutable content
/// revision: the artifact digest it names, the reason pointers it cites and
/// how far that reason reaches. It carries the subject's own confidence;
/// `None` is "not judged yet" and is never replaced by a default number.
///
/// It is the domain view of the attitude, read from the unit's own
/// configuration. The canonical content/attitude/confidence type is owned
/// elsewhere; this record delegates to it rather than opening a second store.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AdoptionRecord {
    pub decision: String,
    pub method: String,
    /// The evidence the node verified. A trial attempt is a runner-owned
    /// record of a trial this installation ran; an observation is bytes this
    /// installation holds.
    pub evidence: Vec<AdoptionEvidenceFact>,
    /// Whether every cited evidence item resolved against this installation.
    pub evidence_verified: bool,
    /// Whether the evidence carries a measurement. Only a trial attempt that
    /// recorded one can.
    pub empirical: bool,
    /// What the cited trials can carry, classified by the node that recorded
    /// them: `measured`, `partial`, `inconclusive` or `unexecuted`.
    ///
    /// It is absent on records written before the node classified evidence.
    /// Such a record's `empirical` flag is the judgement that was recorded at
    /// the time and is never rewritten here; its evidence was not classified,
    /// so nothing in this projection claims it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<String>,
    /// The subject's stated confidence in this judgement.
    ///
    /// Three states, because they are different facts: the key is absent on a
    /// record written before this installation recorded confidence at all;
    /// `null` means the subject explicitly stated none, which is recorded as
    /// unknown rather than a filled-in default; a number is what it stated.
    /// It maps onto the canonical attitude confidence as `None` /
    /// `Some(Unknown)` / `Some(Stated { value })`.
    #[serde(
        default,
        deserialize_with = "claimed_confidence",
        skip_serializing_if = "Option::is_none"
    )]
    pub confidence: Option<Option<f64>>,
    pub notes: Option<String>,
    pub recorded_at: String,
}

impl AdoptionRecord {
    /// The confidence the subject stated, when it stated one.
    ///
    /// Callers ask this instead of unwrapping the recorded shape: an absent
    /// value and an explicit unknown both mean "no number", and only a stated
    /// number is a reading of the subject's own judgement.
    pub fn stated_confidence(&self) -> Option<f64> {
        self.confidence.flatten()
    }
}

/// Read the recorded confidence without collapsing "absent" into "unknown".
///
/// A value this reading cannot use is treated as "no number stated" rather
/// than as a parse failure: losing the whole recorded attitude because one
/// field is unrecognisable would rewrite the judgement by omission.
fn claimed_confidence<'de, D>(deserializer: D) -> Result<Option<Option<f64>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let recorded = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(Some(match recorded {
        Some(value) => value.as_f64().filter(|value| value.is_finite()),
        None => None,
    }))
}

/// One verified piece of evidence behind a recorded judgement.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct AdoptionEvidenceFact {
    pub kind: String,
    pub verified: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_digest: Option<String>,
    /// What this cited attempt recorded, when the node classified it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<String>,
    /// The terminal outcome of the cited attempt's trial row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// The environment the cited run was bound to. A command trial has no
    /// plan, so this is what binds it to the machine it ran on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment_digest: Option<String>,
    /// The receipts the cited run wrote, and how many were judge-scored
    /// facts of a slot its own plan named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scored: Option<u64>,
    /// The sample slots the attempt's own plan named, when it names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub planned_slots: Option<u64>,
}

/// The metadata a cognition unit carries next to its body.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct CognitionMetadata {
    pub title: String,
    pub capability_card: String,
    pub why: Option<String>,
    pub cues: Vec<String>,
    pub negative_cues: Vec<String>,
    pub applicability: Option<String>,
    pub knowledge: Vec<String>,
    pub provenance_refs: Vec<String>,
    pub learning: Option<LearningRecord>,
    pub supersedes: Vec<SupersedesRef>,
}

// -------------------------------------------------------------- package ---

/// One authored cognition unit, before it is installed.
///
/// The authored form is the minimal package: an entry file with
/// a small frontmatter and a body. The body is the material the model reads;
/// the frontmatter carries the identity, the card and the provenance.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CognitionPackage {
    pub unit_id: String,
    pub kind: UnitKind,
    pub revision: String,
    pub title: String,
    pub capability_card: String,
    pub why: Option<String>,
    pub cues: Vec<String>,
    pub negative_cues: Vec<String>,
    pub applicability: Option<String>,
    pub knowledge: Vec<String>,
    pub provenance_refs: Vec<String>,
    pub learning: Option<LearningRecord>,
    pub supersedes: Vec<SupersedesRef>,
    /// Capability and topic names this unit declares it provides. They are
    /// what an abstract dependency resolves against.
    pub provides: Vec<String>,
    /// Declared dependencies on other units.
    pub dependencies: Vec<DependencySpec>,
    /// The intuition body: the material the model reads.
    pub body: String,
    /// The whole authored entry, frontmatter included. This is the artifact
    /// the unit stores, so the installed content stays self-describing.
    pub entry_text: String,
    /// Whether the unit is offered after installation.
    pub enabled: bool,
}

impl CognitionPackage {
    /// The authored entry bytes of this package.
    pub fn entry_bytes(&self) -> Vec<u8> {
        self.entry_text.as_bytes().to_vec()
    }

    /// The metadata of this package.
    pub fn metadata(&self) -> CognitionMetadata {
        CognitionMetadata {
            title: self.title.clone(),
            capability_card: self.capability_card.clone(),
            why: self.why.clone(),
            cues: self.cues.clone(),
            negative_cues: self.negative_cues.clone(),
            applicability: self.applicability.clone(),
            knowledge: self.knowledge.clone(),
            provenance_refs: self.provenance_refs.clone(),
            learning: self.learning.clone(),
            supersedes: self.supersedes.clone(),
        }
    }

    /// The unit descriptor that carries this package's metadata.
    pub fn descriptor(&self, artifact_digest: Digest) -> UnitDescriptor {
        UnitDescriptor {
            unit_id: self.unit_id.clone(),
            kind: self.kind,
            revision: self.revision.clone(),
            artifact_digest,
            provides: self.provides.clone(),
            dependencies: self.dependencies.clone(),
            config: json!({ "cognition": serde_json::to_value(self.metadata()).unwrap_or(Value::Null) }),
            applicability: self.applicability.clone().map(|notes| Applicability {
                os: None,
                arch: None,
                runtime: None,
                notes: Some(notes),
            }),
        }
    }

    /// The transferable package of this unit.
    pub fn export(&self) -> Result<(UnitExport, Digest)> {
        let bytes = self.entry_bytes();
        let digest = Digest::blake3(&bytes);
        let export = UnitExport {
            schema: UNIT_SCHEMA,
            root_unit_id: self.unit_id.clone(),
            root_revision: Some(self.revision.clone()),
            root_artifact_digest: Some(digest.clone()),
            origin_node: None,
            enabled: self.enabled,
            packages: vec![UnitPackage {
                unit: self.descriptor(digest.clone()),
                artifact_base64: shenko_node::b64_encode(&bytes),
                evidence: vec![],
                resolved_dependencies: None,
            }],
        };
        Ok((export, digest))
    }
}

/// Parse one authored cognition entry.
///
/// The frontmatter is the minimal form: `key: value` or
/// `key: [a, b]` lines between `---` markers. Everything after the closing
/// marker is the body.
pub fn parse_cognition_entry(content: &str, entry_path: &Path) -> Result<CognitionPackage> {
    let content = content.strip_prefix('\u{feff}').unwrap_or(content);
    ensure!(
        content.len() <= MAX_ENTRY_BYTES,
        "cognition entry {} exceeds the size bound",
        entry_path.display()
    );
    let (frontmatter, body) = split_frontmatter(content, entry_path)?;
    let unit_id = frontmatter
        .get("id")
        .cloned()
        .with_context(|| format!("{} has no `id` in frontmatter", entry_path.display()))?;
    let revision = frontmatter
        .get("version")
        .cloned()
        .with_context(|| format!("{} has no `version` in frontmatter", entry_path.display()))?;
    let kind = match frontmatter.get("kind").map(String::as_str) {
        Some("perception") => UnitKind::Perception,
        Some("awareness") | None => UnitKind::Awareness,
        Some("skill") => UnitKind::Skill,
        Some("code") => UnitKind::Code,
        Some(other) => anyhow::bail!("{} has an unknown unit kind '{other}'", entry_path.display()),
    };
    ensure!(!body.is_empty(), "{} has no body after the frontmatter", entry_path.display());
    let capability_card = frontmatter
        .get("capability_card")
        .cloned()
        .or_else(|| first_heading(&body))
        .unwrap_or_else(|| unit_id.clone());
    let learning = match frontmatter.get("learning_source_ref") {
        Some(source_ref) => Some(LearningRecord {
            source_kind: frontmatter
                .get("learning_source_kind")
                .cloned()
                .unwrap_or_else(|| "external_text".to_string()),
            source_ref: source_ref.clone(),
            source_digest: frontmatter.get("learning_source_digest").cloned(),
            source_verified: false,
            verified_by: "claimed".to_string(),
            learned_at: chrono::Utc::now().to_rfc3339(),
            state: frontmatter
                .get("learning_state")
                .cloned()
                .unwrap_or_else(|| "candidate".to_string()),
        }),
        None => None,
    };
    let supersedes = frontmatter
        .get("supersedes")
        .map(|raw| parse_supersedes(raw, entry_path))
        .transpose()?
        .unwrap_or_default();
    Ok(CognitionPackage {
        unit_id,
        kind,
        revision,
        title: frontmatter
            .get("title")
            .cloned()
            .unwrap_or_else(|| capability_card.clone()),
        capability_card,
        why: frontmatter.get("why").cloned(),
        cues: list_field(&frontmatter, &["cues"]),
        negative_cues: list_field(&frontmatter, &["negative_cues", "negative_cues"]),
        applicability: frontmatter.get("applicability").cloned(),
        knowledge: list_field(&frontmatter, &["knowledge"]),
        provenance_refs: list_field(&frontmatter, &["provenance", "provenance_refs"]),
        learning,
        supersedes,
        provides: list_field(&frontmatter, &["provides"]),
        dependencies: Vec::new(),
        body,
        entry_text: content.to_string(),
        enabled: frontmatter
            .get("enabled")
            .map(|value| value != "false" && value != "no")
            .unwrap_or(true),
    })
}

/// 仅淘汰发行过的种子，版本号相同的本地修订仍归安装者所有。
pub const RETIRED_SEEDS: &[(&str, &str)] = &[
    ("subject.child-frame", "0.1.0"),
    ("subject.child-frame", "0.2.0"),
    ("subject.idle", "0.1.0"),
    ("subject.idle", "0.2.0"),
    ("subject.idle", "0.3.0"),
    ("awareness.own-time", "0.1.0"),
    ("awareness.rest", "0.1.0"),
    ("awareness.participation", "0.1.0"),
    ("awareness.reading-the-room", "0.1.0"),
];

pub fn is_retired_seed(unit: &CognitionUnit) -> bool {
    let key = (unit.unit_id.as_str(), unit.revision.as_str());
    if !RETIRED_SEEDS.contains(&key) {
        return false;
    }
    let matches = |entry: &[u8]| Digest::blake3(entry).0 == unit.artifact_digest;
    match key {
        ("subject.child-frame", "0.2.0") => {
            matches(include_bytes!("../retired-seeds/child-frame-0.2.0.txt"))
        }
        // 文档迁移只改了 provenance，两个发行版本都保留了同一版本号。
        ("subject.idle", "0.1.0") => matches(include_bytes!("../retired-seeds/idle-0.1.0-original.txt"))
            || matches(include_bytes!("../retired-seeds/idle-0.1.0.txt")),
        ("subject.idle", "0.2.0") => matches(include_bytes!("../retired-seeds/idle-0.2.0.txt")),
        ("subject.idle", "0.3.0") => matches(include_bytes!("../retired-seeds/idle-0.3.0.txt")),
        ("awareness.own-time", "0.1.0") => {
            matches(include_bytes!("../retired-seeds/own-time-0.1.0.txt"))
        }
        ("awareness.rest", "0.1.0") => matches(include_bytes!("../retired-seeds/rest-0.1.0.txt")),
        ("awareness.participation", "0.1.0") => {
            matches(include_bytes!("../retired-seeds/participation-0.1.0-spec57-4.txt"))
                || matches(include_bytes!("../retired-seeds/participation-0.1.0.txt"))
        }
        ("awareness.reading-the-room", "0.1.0") => {
            matches(include_bytes!("../retired-seeds/reading-the-room-0.1.0.txt"))
        }
        // 原有 child-frame 迁移淘汰了已无法执行的文本调用协议。
        _ => true,
    }
}

/// The built-in seed units shipped with this installation.
///
/// The seeds are ordinary units: they are installed into the same authority
/// as every other unit and carry the same version, enable and provenance
/// facts. Nothing about them is privileged beyond their provenance.
pub fn seed_packages() -> Result<Vec<CognitionPackage>> {
    const SEEDS: &[(&str, &str)] = &[
        (
            "seed-awareness/network-change/AWARENESS.md",
            include_str!("../seed-awareness/network-change/AWARENESS.md"),
        ),
        (
            "seed-awareness/capability-gap/AWARENESS.md",
            include_str!("../seed-awareness/capability-gap/AWARENESS.md"),
        ),
        (
            "seed-awareness/participation/AWARENESS.md",
            include_str!("../seed-awareness/participation/AWARENESS.md"),
        ),
        (
            "seed-awareness/another-way/AWARENESS.md",
            include_str!("../seed-awareness/another-way/AWARENESS.md"),
        ),
        (
            "seed-awareness/own-time/AWARENESS.md",
            include_str!("../seed-awareness/own-time/AWARENESS.md"),
        ),
        (
            "seed-awareness/rest/AWARENESS.md",
            include_str!("../seed-awareness/rest/AWARENESS.md"),
        ),
        (
            "seed-awareness/worth-mending/AWARENESS.md",
            include_str!("../seed-awareness/worth-mending/AWARENESS.md"),
        ),
        (
            "seed-awareness/reading-the-room/AWARENESS.md",
            include_str!("../seed-awareness/reading-the-room/AWARENESS.md"),
        ),
        (
            "seed-awareness/general-principles/AWARENESS.md",
            include_str!("../seed-awareness/general-principles/AWARENESS.md"),
        ),
        (
            "seed-perception/installation-units/PERCEPTION.md",
            include_str!("../seed-perception/installation-units/PERCEPTION.md"),
        ),
        (
            "seed-perception/host-clock/PERCEPTION.md",
            include_str!("../seed-perception/host-clock/PERCEPTION.md"),
        ),
        (
            "seed-perception/runtime-environment/PERCEPTION.md",
            include_str!("../seed-perception/runtime-environment/PERCEPTION.md"),
        ),
        (
            "seed-awareness/subject-frame/AWARENESS.md",
            include_str!("../seed-awareness/subject-frame/AWARENESS.md"),
        ),
        (
            "seed-awareness/idle-perception/AWARENESS.md",
            include_str!("../seed-awareness/idle-perception/AWARENESS.md"),
        ),
        (
            "seed-awareness/subject-attention/AWARENESS.md",
            include_str!("../seed-awareness/subject-attention/AWARENESS.md"),
        ),
        (
            "seed-awareness/subject-child-frame/AWARENESS.md",
            include_str!("../seed-awareness/subject-child-frame/AWARENESS.md"),
        ),
    ];
    SEEDS
        .iter()
        .map(|(path, content)| parse_cognition_entry(content, Path::new(path)))
        .collect()
}

// ------------------------------------------------------- capabilities ----

/// The capability contracts whose provider body the harness itself reads.
///
/// A revision that changes which version provides one of them changes what
/// the subject's next step is built from, so it is a self-modification and
/// leaves a reason-bearing attitude record
/// (cognition-units spec §57.9).
pub const HARNESS_READ_CAPABILITIES: [&str; 7] = [
    CAP_SUBJECT_FRAME,
    CAP_ATTENTION_POLICY,
    CAP_IDLE_PERCEPTION,
    CAP_CHILD_ROLE_FRAME,
    CAP_SUBJECT_CONSTITUTION,
    CAP_SUBJECT_CONSTITUTION_PINNED,
    CAP_COGNITION_DISCLOSURE_PINNED,
];

/// Whether a version's declarations name a contract the harness reads.
pub fn reads_harness_capability(provides: &[String]) -> bool {
    provides
        .iter()
        .any(|name| HARNESS_READ_CAPABILITIES.contains(&name.as_str()))
}

/// The resolution of one capability contract against the installation.
///
/// `Absent` means nothing installed provides it and the compiled fallback
/// applies. `Ambiguous` means two or more DISTINCT units provide it: the
/// harness does not pick one silently, it keeps the compiled fallback and
/// tells the subject, because which frame is in force is the subject's own
/// decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CapabilityUnit {
    /// Exactly one unit provides the capability; this is its current body.
    Installed {
        unit_id: String,
        revision: String,
        body: String,
    },
    /// Nothing installed provides the capability.
    Absent,
    /// More than one distinct unit provides the capability.
    Ambiguous { candidates: Vec<CapabilityCandidate> },
}

impl CapabilityUnit {
    /// The installed body, when exactly one unit provides the capability.
    pub fn body(&self) -> Option<&str> {
        match self {
            CapabilityUnit::Installed { body, .. } => Some(body.as_str()),
            _ => None,
        }
    }

    /// Whether the resolution is ambiguous between distinct units.
    pub fn is_ambiguous(&self) -> bool {
        matches!(self, CapabilityUnit::Ambiguous { .. })
    }
}

impl CognitionCatalog {
    /// Resolve one capability contract against the installed units.
    ///
    /// Only enabled units count: a unit the subject retired is not a
    /// provider. The current revision of the single providing unit is
    /// returned; several DISTINCT unit ids are an ambiguity, not a race.
    pub fn capability_unit(&self, capability: &str) -> Result<CapabilityUnit> {
        let installed = self.units()?;
        let mut providers: Vec<&CognitionUnit> = installed
            .iter()
            .filter(|unit| unit.enabled && unit.provides.iter().any(|name| name == capability))
            .collect();
        providers.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
        match providers.len() {
            0 => Ok(CapabilityUnit::Absent),
            1 => {
                let unit = providers[0];
                let read = self.read(&unit.unit_id, &unit.revision)?;
                Ok(CapabilityUnit::Installed {
                    unit_id: unit.unit_id.clone(),
                    revision: unit.revision.clone(),
                    body: read.body,
                })
            }
            _ => Ok(CapabilityUnit::Ambiguous {
                candidates: providers
                    .into_iter()
                    .map(|unit| CapabilityCandidate {
                        unit_id: unit.unit_id.clone(),
                        revision: unit.revision.clone(),
                    })
                    .collect(),
            }),
        }
    }

    /// Resolve all enabled constitution chapters (`cap.subject-constitution`)
    /// in deterministic `unit_id` order. Returns an empty list when no
    /// constitution unit is installed or enabled.
    pub fn constitution_chapters(&self) -> Result<Vec<ConstitutionChapter>> {
        let installed = self.units()?;
        let mut providers: Vec<&CognitionUnit> = installed
            .iter()
            .filter(|unit| {
                unit.enabled
                    && unit
                        .provides
                        .iter()
                        .any(|name| name == CAP_SUBJECT_CONSTITUTION)
            })
            .collect();
        providers.sort_by(|left, right| left.unit_id.cmp(&right.unit_id));
        let mut chapters = Vec::with_capacity(providers.len());
        for unit in providers {
            let body = self.read_full_body(&unit.unit_id, &unit.revision)?;
            let pinned = unit
                .provides
                .iter()
                .any(|name| name == CAP_SUBJECT_CONSTITUTION_PINNED);
            chapters.push(ConstitutionChapter {
                unit_id: unit.unit_id.clone(),
                revision: unit.revision.clone(),
                title: unit.title.clone(),
                capability_card: unit.capability_card.clone(),
                body,
                pinned,
            });
        }
        Ok(chapters)
    }

    /// Read one unit's complete authored body up to [`MAX_ENTRY_BYTES`] without
    /// applying the 16 KiB [`MAX_BODY_BYTES`] tool-response truncation bound.
    fn read_full_body(&self, unit_id: &str, revision: &str) -> Result<String> {
        let node = self.node.lock();
        let facts = node.retained_unit_facts(unit_id)?;
        let has_revision = facts.iter().any(|fact| fact.revision == revision);
        if !has_revision {
            if facts.is_empty() {
                anyhow::bail!("unit '{unit_id}' is not installed (no retained revisions)");
            }
            let mut available = Vec::new();
            for item in &facts {
                if !available.contains(&item.revision.as_str()) {
                    available.push(item.revision.as_str());
                }
            }
            anyhow::bail!(
                "unit '{unit_id}' has no retained revision '{revision}' (available revisions: {})",
                available.join(", ")
            );
        }
        let content = node.unit_content(unit_id, revision, None)?;
        ensure!(
            content.bytes.len() <= MAX_ENTRY_BYTES,
            "unit '{unit_id}@{revision}' exceeds the {MAX_ENTRY_BYTES}-byte entry bound"
        );
        let entry_text = String::from_utf8_lossy(&content.bytes);
        Ok(strip_frontmatter(&entry_text))
    }
}

// --------------------------------------------------------------- facts ----

/// One installed dependency edge.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct DependencyFact {
    pub edge_id: String,
    pub strength: String,
    pub status: String,
    pub selected_unit_id: Option<String>,
    pub selected_revision: Option<String>,
    pub selected_artifact_digest: Option<String>,
    pub reason: String,
}

/// The durable facts of one installed cognition unit.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitionUnit {
    pub unit_id: String,
    pub kind: UnitKind,
    pub revision: String,
    pub artifact_digest: String,
    pub current: bool,
    pub enabled: bool,
    pub state: CognitionState,
    pub title: String,
    pub capability_card: String,
    pub why: Option<String>,
    pub cues: Vec<String>,
    pub negative_cues: Vec<String>,
    pub applicability: Option<String>,
    pub knowledge: Vec<String>,
    pub provenance_refs: Vec<String>,
    pub learning: Option<LearningRecord>,
    pub adoption: Option<AdoptionRecord>,
    pub supersedes: Vec<SupersedesRef>,
    pub superseded_by: Vec<SupersedesRef>,
    pub provides: Vec<String>,
    pub dependencies: Vec<DependencyFact>,
    pub imported_at: String,
    pub origin_node: Option<String>,
}

impl CognitionUnit {
    /// Whether this installed unit is a metapackage — a group of units
    /// installed together (docs/specs/cognition-units.md#spec-51-3) — rather
    /// than one cognitive content unit.
    pub fn is_metapackage(&self) -> bool {
        self.kind == UnitKind::Metapackage
    }
}

/// The short index entry of one installed cognition unit.
///
/// A card states installation facts only. The call that fetches the body is a
/// property of the reader — the subject delegates, a child calls the tool its
/// own delegation granted — so the index names it per reader instead of
/// freezing one role's syntax into the shared fact.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitionCard {
    pub unit_id: String,
    pub kind: UnitKind,
    pub revision: String,
    pub artifact_digest: String,
    pub title: String,
    pub capability_card: String,
    /// Earlier archived cards did not record the descriptor's declarations or enable flag.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provides: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    pub cues: Vec<String>,
    pub negative_cues: Vec<String>,
    pub applicability: Option<String>,
    pub state: CognitionState,
    pub adoption: Option<String>,
    /// Whether a measurement this installation ran backs this unit.
    pub empirical: bool,
    /// What the evidence behind the recorded judgement can carry, when the
    /// node classified it: `measured`, `partial`, `inconclusive` or
    /// `unexecuted`. Absent when the version carries no classified evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurement: Option<String>,
    /// What this node has actually observed for this perception unit version.
    ///
    /// Only perception units carry one: an awareness, Skill or code unit is
    /// material, not an observation. `unknown` and `unavailable` are real
    /// states and neither means the thing being watched is fine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perception: Option<PerceptionStatus>,
}

/// The content of one unit at one exact version.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitionRead {
    pub unit_id: String,
    pub revision: String,
    pub artifact_digest: String,
    pub kind: UnitKind,
    pub enabled: bool,
    pub current: bool,
    pub title: String,
    pub capability_card: String,
    /// Declarations from this exact retained descriptor, when the reader recorded them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provides: Option<Vec<String>>,
    /// The intuition body, without the frontmatter.
    pub body: String,
    pub body_truncated: bool,
    /// The whole authored entry, frontmatter included.
    pub entry_text: String,
    pub entry_truncated: bool,
    pub provenance_refs: Vec<String>,
    pub learning: Option<LearningRecord>,
    pub adoption: Option<AdoptionRecord>,
    pub supersedes: Vec<SupersedesRef>,
    pub superseded_by: Vec<SupersedesRef>,
    pub dependencies: Vec<DependencyFact>,
}

/// A fresh view of the installation.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogSnapshot {
    /// Increases on every refresh; a caller that holds an older snapshot can
    /// tell that the installation moved on.
    pub generation: u64,
    pub units: Vec<CognitionUnit>,
}

/// One bounded page of the discovery index.
///
/// The revision identifies the installation the page was cut from. A caller
/// that holds a page from an older installation must ask again: mixing pages
/// of two installations would show units that no longer exist and hide units
/// that do.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitionDiscovery {
    /// The installation revision this page was cut from.
    pub catalog_revision: u64,
    /// How many units the installation offers in total.
    pub total: usize,
    /// The index of the first card in this page.
    pub start: usize,
    /// How many cards this page carries.
    pub count: usize,
    /// The index of the first card that is not in this page.
    pub next_start: Option<usize>,
    /// The cards of this page.
    pub cards: Vec<CognitionCard>,
}

/// One observation registered against a unit version.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitionObservation {
    pub digest: String,
    pub kind: String,
    pub bytes: u64,
    pub recorded_at: String,
    /// Whether this installation still holds the observation bytes.
    pub bytes_held: bool,
}

/// The registered observations of one retained unit version.
///
/// An observation is bound to the exact version that was installed when it
/// was taken. A replacement version never inherits it, and a receipt that
/// names the older version has to be able to read it back after the source
/// or the version was replaced.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CognitionRetainedObservations {
    pub revision: String,
    pub artifact_digest: String,
    /// Whether this is the version the installation currently offers.
    pub current: bool,
    pub observations: Vec<CognitionObservation>,
}

// -------------------------------------------------------------- catalog ----

/// The read model over the installation authority.
///
/// The catalog owns no installation state of its own: it reads the Node's
/// units and writes back through the Node. A refresh re-reads the authority
/// and reports the new generation.
pub struct CognitionCatalog {
    node: Arc<Mutex<Node>>,
    installation_reader: shenko_node::InstalledUnitFactsReader,
    generation: RwLock<u64>,
    /// The live half of the same catalogue: which source speaks for which
    /// exact installed perception revision, and what it last observed. It
    /// holds no installation state — a source is bound only to a revision the
    /// Node actually holds.
    perception: PerceptionRegistry,
}

impl CognitionCatalog {
    /// Wrap the installation authority this instance already owns.
    pub fn new(node: Arc<Mutex<Node>>) -> Self {
        let installation_reader = node.lock().installed_unit_facts_reader();
        Self {
            node,
            installation_reader,
            generation: RwLock::new(0),
            perception: PerceptionRegistry::new(),
        }
    }

    /// The installation authority used by owned preparation and unit writes.
    pub fn node(&self) -> &Arc<Mutex<Node>> {
        &self.node
    }

    /// The observation sources bound to exact installed perception revisions.
    pub fn perception(&self) -> &PerceptionRegistry {
        &self.perception
    }

    /// The current generation of the read model.
    pub fn generation(&self) -> u64 {
        *self.generation.read()
    }

    /// The revision of the installation this view reads.
    ///
    /// The revision is derived from the installation facts themselves, so two
    /// processes that see the same installation agree on it and any change to
    /// the installation changes it. A page of the discovery index carries the
    /// revision it was cut from; a caller that sees a different revision
    /// knows the page is stale.
    pub fn catalog_revision(&self) -> Result<u64> {
        let facts = self.facts()?;
        revision_of(&facts)
    }

    /// Re-read the installation authority.
    pub fn refresh(&self) -> Result<CatalogSnapshot> {
        let units = self.units()?;
        let mut generation = self.generation.write();
        *generation += 1;
        Ok(CatalogSnapshot {
            generation: *generation,
            units,
        })
    }

    /// Every installed unit, current versions only.
    pub fn units(&self) -> Result<Vec<CognitionUnit>> {
        let facts = self.facts()?;
        Ok(facts.iter().map(unit_from_fact).collect())
    }

    /// Every retained version of one unit, newest relation first.
    pub fn versions(&self, unit_id: &str) -> Result<Vec<CognitionUnit>> {
        let node = self.node.lock();
        let facts = node.retained_unit_facts(unit_id)?;
        Ok(facts.iter().map(unit_from_fact).collect())
    }

    /// One reading of the installation authority.
    ///
    /// A projection derives its cards, its revision and its observation
    /// bindings from one reading, so the index can never mix units of two
    /// installations or answer with a source bound to a version that reading
    /// no longer contains.
    fn facts(&self) -> Result<Vec<shenko_node::InstalledUnitFact>> {
        self.installation_reader.read()
    }

    /// The short index of the installed cognition units.
    ///
    /// The index carries the card of every unit that authored one. A unit
    /// without a card is still installed and still readable; it simply has
    /// nothing to disclose before it is read.
    pub fn cards(&self) -> Result<Vec<CognitionCard>> {
        let facts = self.facts()?;
        self.cards_from(&facts, None)
    }

    /// The cards of one reading of the installation.
    fn cards_from(
        &self,
        facts: &[shenko_node::InstalledUnitFact],
        provides: Option<&str>,
    ) -> Result<Vec<CognitionCard>> {
        // Unversioned roles and topics are literal declarations. Typed contracts
        // use the Node's name and major-version comparison, also used on install.
        let contract = provides
            .filter(|name| shenko_node::CapabilityContract::is_contract_ref(name) && name.contains('/'))
            .map(shenko_node::CapabilityContract::parse)
            .transpose()?;
        // Preparation owns source construction, reconciliation and archival.
        // The independently read installation selects the exact cache key;
        // a replacement cannot inherit its predecessor's observation.
        Ok(facts
            .iter()
            .filter(|fact| match (&contract, provides) {
                (Some(contract), _) => fact.descriptor.provides_contract(contract),
                (_, Some(name)) => fact.descriptor.provides.iter().any(|declared| declared == name),
                _ => true,
            })
            .map(unit_from_fact)
            .filter(|unit| {
                provides.is_some() || (!unit.capability_card.is_empty() && matches!(
                    unit.state,
                    CognitionState::Enabled | CognitionState::Candidate | CognitionState::Adopted
                ))
            })
            .map(|unit| {
                // A perception unit's card carries the observation this node
                // holds for this exact version. Reading the definition does
                // not produce one, so an unbound or silent source is reported
                // as `unknown` rather than as a healthy fact.
                let perception = (unit.kind == UnitKind::Perception).then(|| {
                    self.perception.cached(&PerceptionBinding {
                        unit_id: unit.unit_id.clone(),
                        revision: unit.revision.clone(),
                        artifact_digest: unit.artifact_digest.clone(),
                    })
                });
                CognitionCard {
                    unit_id: unit.unit_id.clone(),
                    kind: unit.kind,
                    revision: unit.revision.clone(),
                    artifact_digest: unit.artifact_digest.clone(),
                    title: unit.title.clone(),
                    capability_card: unit.capability_card,
                    provides: Some(unit.provides),
                    enabled: Some(unit.enabled),
                    cues: unit.cues.clone(),
                    negative_cues: unit.negative_cues.clone(),
                    applicability: unit.applicability.clone(),
                    state: unit.state,
                    adoption: unit.adoption.as_ref().map(|adoption| adoption.decision.clone()),
                    empirical: unit
                        .adoption
                        .as_ref()
                        .is_some_and(|adoption| adoption.empirical && adoption.evidence_verified),
                    measurement: unit
                        .adoption
                        .as_ref()
                        .and_then(|adoption| adoption.measurement.clone()),
                    perception,
                }
            })
            .collect())
    }

    /// The bounded index text disclosed to the model.
    ///
    /// Only the cards travel. The body of a unit is read on demand at its
    /// exact version, so the disclosure stays small and every unit stays
    /// discoverable even when the library grows: the text never grows past
    /// [`MAX_INDEX_BYTES`], and the cards that did not fit are reached
    /// through the paginated index the last line names.
    pub fn disclosure(&self) -> Result<String> {
        self.disclosure_at(0)
    }

    /// A bounded, reproducible rotation from the canonical catalogue. The
    /// subject supplies its durable step number; retrying one step keeps the
    /// same selection, while later steps eventually expose every card.
    pub fn disclosure_at(&self, step: u64) -> Result<String> {
        self.render_index_at(Some(CognitionCall::Delegate), step)
    }

    /// The same bounded index, rendered for one reader.
    ///
    /// `call` names the form that fetches a body for this reader. `None` means
    /// this reader may not fetch bodies this turn: the index still says what
    /// is installed — main and children share every discoverable unit — but
    /// it does not advertise a call the reader cannot make.
    pub fn render_index(&self, call: Option<CognitionCall>) -> Result<String> {
        self.render_index_at(call, 0)
    }

    pub fn render_index_at(&self, call: Option<CognitionCall>, rotation: u64) -> Result<String> {
        let facts = self.facts()?;
        let revision = revision_of(&facts)?;
        let cards = self.cards_from(&facts, None)?;
        let total = cards.len();
        let start = if total == 0 { 0 } else { (rotation % total as u64) as usize };
        // The footer names the total, the revision and the exact next call.
        // Its size is bounded by construction, so reserving room for it keeps
        // the whole disclosure inside the bound.
        const FOOTER_RESERVE: usize = 320;
        let budget = MAX_INDEX_BYTES.saturating_sub(FOOTER_RESERVE);
        let now = chrono::Utc::now();
        let pinned_indices: Vec<usize> = cards
            .iter()
            .enumerate()
            .filter_map(|(idx, card)| is_disclosure_pinned(card).then_some(idx))
            .collect();
        let has_rotating = pinned_indices.len() < total;
        // Reserve at most half the index budget for pinned units whenever
        // non-pinned cards exist so the cyclic rotation pool can never starve.
        let pinned_budget = if has_rotating { budget / 2 } else { budget };
        let mut lines: Vec<String> = Vec::new();
        let mut included = vec![false; total];
        let mut used = 0_usize;
        let mut pinned_shown = 0_usize;
        if !pinned_indices.is_empty() {
            let pinned_start = (rotation % pinned_indices.len() as u64) as usize;
            for &idx in pinned_indices
                .iter()
                .cycle()
                .skip(pinned_start)
                .take(pinned_indices.len())
            {
                let full_line = card_line(&cards[idx], call, now);
                let chosen = if used + full_line.len() < pinned_budget {
                    Some(full_line)
                } else if pinned_shown == 0 {
                    let compact = compact_pinned_card_line(&cards[idx], call, now);
                    (used + compact.len() < pinned_budget).then_some(compact)
                } else {
                    None
                };
                let Some(line) = chosen else {
                    break;
                };
                used += line.len() + 1;
                lines.push(line);
                included[idx] = true;
                pinned_shown += 1;
            }
        }
        let mut rotating_indices: Vec<usize> = Vec::new();
        for offset in 0..total {
            let idx = (start + offset) % total;
            if included[idx] {
                continue;
            }
            let line = card_line(&cards[idx], call, now);
            if used + line.len() + 1 > budget {
                break;
            }
            used += line.len() + 1;
            lines.push(line);
            included[idx] = true;
            rotating_indices.push(idx);
        }
        let next_index = |rotating: &[usize]| -> usize {
            if total == 0 {
                0
            } else if let Some(&last) = rotating.last() {
                (last + 1) % total
            } else {
                start
            }
        };
        // A page past the end has no reader-independent continuation: the
        // footer only offers one when this reader can actually make the call.
        let footer = |shown: usize, pinned_count: usize, next: usize| -> String {
            let pinned_note = if pinned_count > 0 {
                format!("，其中常驻 {pinned_count} 个")
            } else {
                String::new()
            };
            if shown >= total {
                return format!(
                    "（共 {total} 个单元，已全部显示{pinned_note}；目录修订 {revision}；轮转 {rotation}，起点 {start}）\n"
                );
            }
            match call.and_then(|call| list_op_for(call, next, MAX_PAGE_CARDS, revision)) {
                Some(op) => format!(
                    "（共 {total} 个单元，此处显示 {shown} 个{pinned_note}；目录修订 {revision}；轮转 {rotation}，起点 {start}；其余按规范序号分页读取：{op}）\n"
                ),
                None => format!(
                    "（共 {total} 个单元，此处显示 {shown} 个{pinned_note}；目录修订 {revision}；轮转 {rotation}，起点 {start}；其余本轮不可分页读取）\n"
                ),
            }
        };
        let mut shown = lines.len();
        let mut text = String::new();
        for line in &lines {
            text.push_str(line);
            text.push('\n');
        }
        text.push_str(&footer(shown, pinned_shown, next_index(&rotating_indices)));
        if text.len() > MAX_INDEX_BYTES {
            // The reserve is generous, but the bound is the contract: drop
            // whole cards until the text fits rather than truncating one.
            while text.len() > MAX_INDEX_BYTES && !lines.is_empty() {
                lines.pop();
                if !rotating_indices.is_empty() {
                    rotating_indices.pop();
                } else {
                    pinned_shown = pinned_shown.saturating_sub(1);
                }
                shown = lines.len();
                text.clear();
                for line in &lines {
                    text.push_str(line);
                    text.push('\n');
                }
                text.push_str(&footer(shown, pinned_shown, next_index(&rotating_indices)));
            }
        }
        Ok(text)
    }

    /// One bounded page of the discovery index.
    ///
    /// The page is cut from the current installation and carries its
    /// revision. `start` is the index of the first card, so a caller that
    /// continues where the disclosure stopped never skips a card and never
    /// sees one twice.
    pub fn discovery(&self, start: usize, count: usize) -> Result<CognitionDiscovery> {
        self.discovery_for(start, count, None)
    }

    /// With a declaration selector, include disabled providers and units with no
    /// authored card. Their declaration and current enable state are distinct facts.
    pub fn discovery_for(
        &self,
        start: usize,
        count: usize,
        provides: Option<&str>,
    ) -> Result<CognitionDiscovery> {
        let count = count.clamp(1, MAX_PAGE_CARDS);
        let facts = self.facts()?;
        let revision = revision_of(&facts)?;
        let cards = self.cards_from(&facts, provides)?;
        let total = cards.len();
        let start = start.min(total);
        let end = start.saturating_add(count).min(total);
        let page: Vec<_> = cards.into_iter().skip(start).take(count).collect();
        let next_start = (end < total).then_some(end);
        Ok(CognitionDiscovery {
            catalog_revision: revision,
            total,
            start,
            count: page.len(),
            next_start,
            cards: page,
        })
    }

    /// The active (or latest retained) revision of `unit_id`, if installed.
    pub fn current_revision(&self, unit_id: &str) -> Result<Option<String>> {
        let node = self.node.lock();
        let facts = node.retained_unit_facts(unit_id)?;
        Ok(facts
            .iter()
            .find(|fact| fact.current)
            .or_else(|| facts.last())
            .map(|fact| fact.revision.clone()))
    }

    /// Read one unit's content at one exact version.
    pub fn read(&self, unit_id: &str, revision: &str) -> Result<CognitionRead> {
        let node = self.node.lock();
        let facts = node.retained_unit_facts(unit_id)?;
        let fact = facts
            .iter()
            .find(|fact| fact.revision == revision)
            .with_context(|| {
                if facts.is_empty() {
                    format!("unit '{unit_id}' is not installed (no retained revisions)")
                } else {
                    let mut available = Vec::new();
                    for item in &facts {
                        if !available.contains(&item.revision.as_str()) {
                            available.push(item.revision.as_str());
                        }
                    }
                    format!(
                        "unit '{unit_id}' has no retained revision '{revision}' (available revisions: {})",
                        available.join(", ")
                    )
                }
            })?;
        let content = node.unit_content(unit_id, revision, None)?;
        let metadata = metadata_from_config(&fact.descriptor.config);
        let entry_text = String::from_utf8_lossy(&content.bytes).to_string();
        let body = strip_frontmatter(&entry_text);
        let (body, body_truncated) = truncate_utf8(&body, MAX_BODY_BYTES);
        let (entry_text, entry_truncated) = truncate_utf8(&entry_text, MAX_BODY_BYTES * 2);
        Ok(CognitionRead {
            unit_id: unit_id.to_string(),
            revision: revision.to_string(),
            artifact_digest: content.artifact_digest.0.clone(),
            kind: content.kind,
            enabled: content.enabled,
            current: content.current,
            title: metadata.title.clone(),
            capability_card: metadata.capability_card,
            provides: Some(fact.descriptor.provides.clone()),
            body,
            body_truncated,
            entry_text,
            entry_truncated,
            provenance_refs: metadata.provenance_refs.clone(),
            learning: metadata.learning.clone(),
            adoption: adoption_from_config(&fact.descriptor.config),
            supersedes: metadata.supersedes.clone(),
            superseded_by: supersedes_from_fact(fact),
            dependencies: dependencies_of(fact),
        })
    }

    /// Export the current unit's authored descriptor, bytes and available
    /// dependency closure through the installation authority.
    pub fn export(&self, unit_id: &str) -> Result<UnitExport> {
        let mut response = self.node.lock().handle_unit_request(UnitRequest::Export {
            unit_id: unit_id.to_owned(),
        })?;
        serde_json::from_value(response.get_mut("export")
            .context("the installation export is missing its package")?.take())
            .context("the installation returned an invalid package export")
    }

    /// Install one authored unit into the installation authority.
    pub fn install(&self, package: &CognitionPackage, package_root: &Path) -> Result<Value> {
        let (export, digest) = package.export()?;
        let mut node = self.node.lock();
        let outcome = node.handle_unit_request(UnitRequest::Import {
            export,
            package_root: package_root.to_string_lossy().into_owned(),
            enable: Some(package.enabled),
        })?;
        Ok(json!({
            "unit_id": package.unit_id,
            "revision": package.revision,
            "artifact_digest": digest,
            "outcome": outcome,
        }))
    }

    /// Switch one unit on or off on this installation.
    pub fn set_enabled(&self, unit_id: &str, enabled: bool) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::SetEnabled {
            unit_id: unit_id.to_string(),
            enabled,
        })
    }

    /// Record how one version was judged, and on which evidence.
    ///
    /// The node verifies every evidence item against its own durable state.
    /// A trial attempt is a record of a trial this installation ran; a stored
    /// observation is bytes this installation holds. Only the first can carry
    /// empirical acceptance. `confidence` is what the subject stated about
    /// its own judgement; `None` records that it has not judged yet.
    pub fn record_adoption(
        &self,
        unit_id: &str,
        revision: &str,
        artifact_digest: &Digest,
        decision: AdoptionDecision,
        method: AdoptionMethod,
        evidence: &[AdoptionEvidence],
        confidence: Option<f64>,
        notes: Option<&str>,
        enable: Option<bool>,
    ) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::RecordAdoption {
            unit_id: unit_id.to_string(),
            revision: revision.to_string(),
            artifact_digest: artifact_digest.clone(),
            decision,
            method,
            evidence: evidence.to_vec(),
            confidence,
            notes: notes.map(str::to_string),
            enable,
        })
    }

    /// Register an observation about one unit version.
    ///
    /// The bytes are stored with their digest and bound to this exact
    /// version, so a later judgement can cite something this installation
    /// really holds. An observation is never empirical acceptance.
    pub fn register_observation(
        &self,
        unit_id: &str,
        revision: &str,
        artifact_digest: &Digest,
        kind: &str,
        bytes: &[u8],
    ) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::RegisterObservation {
            unit_id: unit_id.to_string(),
            revision: revision.to_string(),
            artifact_digest: artifact_digest.clone(),
            kind: kind.to_string(),
            bytes: bytes.to_vec(),
        })
    }

    /// Parse the observation entries of one node response.
    fn parse_observations(value: &Value) -> Vec<CognitionObservation> {
        value
            .get("observations")
            .and_then(Value::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|entry| {
                        Some(CognitionObservation {
                            digest: entry.get("digest")?.as_str()?.to_string(),
                            kind: entry.get("kind")?.as_str()?.to_string(),
                            bytes: entry.get("bytes").and_then(Value::as_u64).unwrap_or(0),
                            recorded_at: entry
                                .get("recorded_at")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string(),
                            bytes_held: entry
                                .get("bytes_held")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// The observations registered for the current unit version.
    pub fn observations(&self, unit_id: &str) -> Result<Vec<CognitionObservation>> {
        let mut node = self.node.lock();
        let value = node.handle_unit_request(UnitRequest::Observations {
            unit_id: unit_id.to_string(),
        })?;
        Ok(Self::parse_observations(&value))
    }

    /// The observations registered for every retained version of one unit.
    ///
    /// A retired source stops producing readings, but the readings it already
    /// registered stay bound to the exact version. This read returns them per
    /// retained version so a later judgement can cite the original
    /// observation instead of the replacement's; `observations` alone answers
    /// only for the current version.
    pub fn retained_observations(
        &self,
        unit_id: &str,
    ) -> Result<Vec<CognitionRetainedObservations>> {
        let mut node = self.node.lock();
        let value = node.handle_unit_request(UnitRequest::RetainedObservations {
            unit_id: unit_id.to_string(),
        })?;
        let versions = value
            .get("versions")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok(versions
            .iter()
            .filter_map(|version| {
                Some(CognitionRetainedObservations {
                    revision: version.get("revision")?.as_str()?.to_string(),
                    artifact_digest: version.get("artifact_digest")?.as_str()?.to_string(),
                    current: version
                        .get("current")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                    observations: Self::parse_observations(version),
                })
            })
            .collect())
    }

    /// The registered observations of one retained, possibly non-current,
    /// version.
    ///
    /// A revision with several retained artifact digests is ambiguous: the
    /// caller has to name the artifact, exactly as an exact-version body read
    /// does. The registry never picks one of them for the caller.
    pub fn observations_at(
        &self,
        unit_id: &str,
        revision: &str,
    ) -> Result<Vec<CognitionObservation>> {
        let mut matching = self
            .retained_observations(unit_id)?
            .into_iter()
            .filter(|version| version.revision == revision);
        let version = matching.next().with_context(|| {
            format!("unit '{unit_id}' has no retained revision '{revision}'")
        })?;
        ensure!(
            matching.next().is_none(),
            "unit '{unit_id}' revision '{revision}' retains several artifacts; name the artifact digest"
        );
        Ok(version.observations)
    }
    /// The trial evidence this installation recorded for one unit.
    ///
    /// The rows are the node's own durable trial records: a local execution
    /// trial of the artifact, or a comparison trial this installation ran.
    /// They are the facts a judgement can cite.
    pub fn trial_evidence(&self, unit_id: &str, after: &str, limit: u32) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::Evidence {
            unit_id: Some(unit_id.to_string()),
            after: after.to_string(),
            limit,
        })
    }

    /// Open a durable trial attempt for one unit version.
    ///
    /// The attempt is opened before the trial runs and closed with the
    /// receipts the run produced, so the measurement belongs to the runner
    /// and not to the caller's description of it.
    pub fn begin_trial(
        &self,
        unit_id: &str,
        revision: &str,
        artifact_digest: &Digest,
        kind: &str,
        plan: &Value,
    ) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::BeginTrial {
            unit_id: unit_id.to_string(),
            revision: revision.to_string(),
            artifact_digest: artifact_digest.clone(),
            kind: kind.to_string(),
            plan: plan.clone(),
        })
    }

    /// Close a trial attempt with the receipts the run produced.
    pub fn finish_trial(
        &self,
        attempt_id: &str,
        outcome: shenko_node::TrialOutcome,
        receipts: &[Value],
    ) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::FinishTrial {
            attempt_id: attempt_id.to_string(),
            outcome,
            receipts: receipts.to_vec(),
        })
    }

    /// The retained versions of one unit and their supersession relations.
    pub fn lineage(&self, unit_id: &str) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::Lineage {
            unit_id: unit_id.to_string(),
        })
    }

    /// The exact retained bytes of one version, read from the installation
    /// authority and digest-verified there.
    ///
    /// The content identity of a version is its artifact digest, so these are
    /// the bytes a cognition content record of that version must carry.
    pub fn version_bytes(
        &self,
        unit_id: &str,
        revision: &str,
        artifact_digest: &Digest,
    ) -> Result<Vec<u8>> {
        let node = self.node.lock();
        ensure!(
            node.retained_unit_fact(unit_id, revision, artifact_digest)?
                .is_some(),
            "unit '{unit_id}' has no retained revision '{revision}' with artifact {artifact_digest}"
        );
        node.unit_object_bytes(artifact_digest)
    }

    /// Return to a retained version of one unit, as a step appended to the
    /// version chain.
    ///
    /// The installation authority owns the selection: it appends the step and
    /// keeps every retained version, artifact and record
    /// (cognition-units spec §51.4). Why the subject returns is
    /// recorded as its attitude, not here.
    pub fn rollback_version(
        &self,
        unit_id: &str,
        revision: &str,
        artifact_digest: &Digest,
    ) -> Result<Value> {
        let mut node = self.node.lock();
        node.handle_unit_request(UnitRequest::RollbackVersion {
            unit_id: unit_id.to_string(),
            revision: revision.to_string(),
            artifact_digest: artifact_digest.clone(),
        })
    }
}

// ------------------------------------------------------------- helpers -----

/// The delegate call that reads one unit's body at one exact version.
pub fn read_op(unit_id: &str, revision: &str) -> String {
    read_op_for(CognitionCall::Delegate, unit_id, revision)
        .expect("a delegating reader can always read a body at its exact version")
}

fn address(call: CognitionCall, tool: &str) -> String {
    match call {
        CognitionCall::Delegate => format!("[delegate:{tool}:{TOOL_VERSION}]"),
        CognitionCall::Tool { .. } => format!("工具 {tool} v{TOOL_VERSION}，参数"),
    }
}

/// The call that reads one unit's body at one exact version, in the syntax of
/// the reader that makes it.
///
/// A reader whose delegation granted no read has no such call, and inventing
/// the address would only produce a refused call.
pub fn read_op_for(call: CognitionCall, unit_id: &str, revision: &str) -> Option<String> {
    if !call.can_read() {
        return None;
    }
    let address = address(call, READ_TOOL);
    Some(format!(
        "{address} {{\"unit_id\":\"{unit_id}\",\"revision\":\"{revision}\"}}"
    ))
}

/// The delegate call that reads one page of the discovery index.
///
/// The revision is part of the call: a page requested against an older
/// revision is refused instead of mixed with the current installation.
pub fn list_op(start: usize, count: usize, catalog_revision: u64) -> String {
    list_op_for(CognitionCall::Delegate, start, count, catalog_revision)
        .expect("a delegating reader can always page the index")
}

/// The call that reads one page of the discovery index, when this reader has
/// one: a child whose delegation granted neither tool has no paginated index
/// to call, and inventing the address would only produce a refused call.
pub fn list_op_for(
    call: CognitionCall,
    start: usize,
    count: usize,
    catalog_revision: u64,
) -> Option<String> {
    if !call.can_list() {
        return None;
    }
    let address = address(call, LIST_TOOL);
    Some(format!(
        "{address} {{\"start\":{start},\"count\":{count},\"catalog_revision\":{catalog_revision}}}"
    ))
}

fn is_disclosure_pinned(card: &CognitionCard) -> bool {
    card.enabled == Some(true)
        && card.provides.as_ref().is_some_and(|provides| {
            provides
                .iter()
                .any(|name| name == CAP_COGNITION_DISCLOSURE_PINNED)
        })
}

fn compact_pinned_card_line(
    card: &CognitionCard,
    call: Option<CognitionCall>,
    now: DateTime<Utc>,
) -> String {
    let (compact_card, _) = truncate_utf8(card.capability_card.trim(), MAX_CARD_BYTES);
    let mut line = format!(
        "- {}@{} [{}] {}",
        card.unit_id,
        card.revision,
        card.kind.as_str(),
        compact_card
    );
    if card.state != CognitionState::Enabled {
        line.push_str(&format!("（状态：{}）", card.state.as_str()));
    }
    if let Some(perception) = card.perception.as_ref() {
        line.push_str(&format!("（{}）", perception.line(now)));
    }
    match call.and_then(|call| read_op_for(call, &card.unit_id, &card.revision)) {
        Some(op) => line.push_str(&format!("。正文按需读取：{op}")),
        None => line.push_str("。本轮没有读取正文的手段，这里只是已安装单元的名录"),
    }
    line
}

fn card_line(card: &CognitionCard, call: Option<CognitionCall>, now: DateTime<Utc>) -> String {
    let mut line = format!(
        "- {}@{} [{}] {}",
        card.unit_id,
        card.revision,
        card.kind.as_str(),
        card.capability_card
    );
    if let Some(names) = &card.provides && !names.is_empty() {
        line.push_str("（声明 ");
        let start = line.len();
        for (index, name) in names.iter().enumerate() {
            if line.len() - start + name.len() > MAX_CARD_BYTES {
                line.push_str(&format!("… 另 {} 项", names.len() - index));
                break;
            }
            if index > 0 {
                line.push_str(", ");
            }
            line.push_str(name);
        }
        line.push('）');
    }
    if !card.cues.is_empty() {
        line.push_str(&format!("（何时想到：{}）", card.cues.join("；")));
    }
    if !card.negative_cues.is_empty() {
        line.push_str(&format!("（通常不适用：{}）", card.negative_cues.join("；")));
    }
    if let Some(applicability) = card.applicability.as_ref() {
        line.push_str(&format!("（适用条件：{applicability}）"));
    }
    if card.state != CognitionState::Enabled {
        line.push_str(&format!("（状态：{}）", card.state.as_str()));
    }
    if let Some(perception) = card.perception.as_ref() {
        line.push_str(&format!("（{}）", perception.line(now)));
    }
    match call.and_then(|call| read_op_for(call, &card.unit_id, &card.revision)) {
        Some(op) => line.push_str(&format!("。正文按需读取：{op}")),
        None => line.push_str("。本轮没有读取正文的手段，这里只是已安装单元的名录"),
    }
    line
}

/// The metadata a unit descriptor carries.
pub fn metadata_from_config(config: &Value) -> CognitionMetadata {
    config
        .get("cognition")
        .and_then(|section| serde_json::from_value::<CognitionMetadata>(section.clone()).ok())
        .unwrap_or_default()
}

/// The recorded adoption of a unit version.
pub fn adoption_from_config(config: &Value) -> Option<AdoptionRecord> {
    config
        .pointer("/cognition/adoption")
        .and_then(|value| serde_json::from_value::<AdoptionRecord>(value.clone()).ok())
}

/// The installation revision of one reading of the facts.
fn revision_of(facts: &[shenko_node::InstalledUnitFact]) -> Result<u64> {
    let bytes = serde_json::to_vec(facts)?;
    let digest = Digest::blake3(&bytes);
    // The digest carries its algorithm ("blake3:<64 hex>"): only the
    // canonical hexadecimal part is a number. Parsing the whole string
    // always failed and reported revision zero for every installation.
    let hex = digest
        .canonical_blake3_hex()
        .context("catalog revision digest is not canonical")?;
    let width = hex.len().min(16);
    u64::from_str_radix(&hex[..width], 16).context("catalog revision is not a number")
}

fn unit_from_fact(fact: &shenko_node::InstalledUnitFact) -> CognitionUnit {
    let metadata = metadata_from_config(&fact.descriptor.config);
    let adoption = adoption_from_config(&fact.descriptor.config);
    let state = if !fact.superseded_by.is_empty() {
        CognitionState::Superseded
    } else if adoption
        .as_ref()
        .is_some_and(|adoption| adoption.decision == "rejected")
    {
        CognitionState::Rejected
    } else if adoption
        .as_ref()
        .is_some_and(|adoption| adoption.decision == "retired")
    {
        CognitionState::Retired
    } else if adoption.as_ref().is_some_and(|adoption| {
        adoption.decision == "adopted" && adoption.empirical && adoption.evidence_verified
    }) {
        // Being switched on is not being measured: only a recorded
        // judgement backed by a trial this installation ran reaches this
        // state.
        CognitionState::Adopted
    } else if fact.enabled {
        CognitionState::Enabled
    } else if metadata
        .learning
        .as_ref()
        .is_some_and(|learning| learning.state == "candidate")
    {
        CognitionState::Candidate
    } else {
        CognitionState::Disabled
    };
    CognitionUnit {
        unit_id: fact.unit_id.clone(),
        kind: fact.kind,
        revision: fact.revision.clone(),
        artifact_digest: fact.artifact_digest.0.clone(),
        current: fact.current,
        enabled: fact.enabled,
        state,
        title: metadata.title.clone(),
        capability_card: metadata.capability_card.clone(),
        why: metadata.why.clone(),
        cues: metadata.cues.clone(),
        negative_cues: metadata.negative_cues.clone(),
        applicability: metadata.applicability.clone(),
        knowledge: metadata.knowledge.clone(),
        provenance_refs: metadata.provenance_refs.clone(),
        learning: metadata.learning.clone(),
        adoption,
        supersedes: metadata.supersedes.clone(),
        superseded_by: supersedes_from_fact(fact),
        provides: fact.descriptor.provides.clone(),
        dependencies: dependencies_of(fact),
        imported_at: fact.imported_at.clone(),
        origin_node: fact.origin_node.clone(),
    }
}

fn supersedes_from_fact(fact: &shenko_node::InstalledUnitFact) -> Vec<SupersedesRef> {
    fact.superseded_by
        .iter()
        .map(|relation| SupersedesRef {
            revision: relation.revision.clone(),
            artifact_digest: relation.artifact_digest.0.clone(),
            reason: relation.reason.clone(),
        })
        .collect()
}

fn dependencies_of(fact: &shenko_node::InstalledUnitFact) -> Vec<DependencyFact> {
    fact.edges
        .iter()
        .map(|edge| DependencyFact {
            edge_id: edge.edge_id.clone(),
            strength: match edge.strength {
                shenko_node::DependencyStrength::Required => "required".to_string(),
                shenko_node::DependencyStrength::Recommended => "recommended".to_string(),
            },
            status: match edge.status {
                shenko_node::EdgeStatus::Satisfied => "satisfied".to_string(),
                shenko_node::EdgeStatus::Omitted => "omitted".to_string(),
                shenko_node::EdgeStatus::Unresolved => "unresolved".to_string(),
                shenko_node::EdgeStatus::LegacyAmbiguous => "legacy_ambiguous".to_string(),
            },
            selected_unit_id: edge.selected_unit_id.clone(),
            selected_revision: edge.selected_revision.clone(),
            selected_artifact_digest: edge.selected_artifact_digest.as_ref().map(|digest| digest.0.clone()),
            reason: edge.reason.clone(),
        })
        .collect()
}

pub(crate) fn truncate_utf8(text: &str, limit: usize) -> (String, bool) {
    if text.len() <= limit {
        return (text.to_string(), false);
    }
    let mut end = limit;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true)
}

fn strip_frontmatter(text: &str) -> String {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return text.trim().to_string();
    }
    let mut body = Vec::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            if line.trim() == "---" {
                closed = true;
            }
            continue;
        }
        body.push(line);
    }
    body.join("\n").trim().to_string()
}

fn parse_supersedes(raw: &str, entry_path: &Path) -> Result<Vec<SupersedesRef>> {
    let raw = raw.trim();
    let inner = raw
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(raw);
    let mut relations = Vec::new();
    for item in inner.split(',') {
        let item = item.trim();
        if item.is_empty() {
            continue;
        }
        let (revision, digest, reason) = match item.split_once('@') {
            Some((revision, digest)) => (revision, digest, None),
            None => anyhow::bail!(
                "{} has a malformed supersedes entry '{item}'; use revision@digest",
                entry_path.display()
            ),
        };
        relations.push(SupersedesRef {
            revision: revision.trim().to_string(),
            artifact_digest: digest.trim().to_string(),
            reason,
        });
    }
    Ok(relations)
}

/// Split `content` into normalized frontmatter keys and the trimmed body.
fn split_frontmatter(
    content: &str,
    entry_path: &Path,
) -> Result<(std::collections::HashMap<String, String>, String)> {
    let mut lines = content.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Ok((std::collections::HashMap::new(), content.trim().to_string()));
    }
    let mut frontmatter = std::collections::HashMap::new();
    let mut body_lines = Vec::new();
    let mut closed = false;
    for line in lines {
        if !closed {
            let trimmed = line.trim();
            if trimmed == "---" {
                closed = true;
                continue;
            }
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let Some((key, value)) = trimmed.split_once(':') else {
                anyhow::bail!(
                    "{}: invalid frontmatter line (expected `key: value`): {trimmed}",
                    entry_path.display()
                );
            };
            frontmatter.insert(normalize_key(key), unquote(value.trim()));
        } else {
            body_lines.push(line);
        }
    }
    if !closed {
        anyhow::bail!(
            "{}: unterminated frontmatter (missing closing `---`)",
            entry_path.display()
        );
    }
    Ok((frontmatter, body_lines.join("\n").trim().to_string()))
}

fn normalize_key(key: &str) -> String {
    key.trim().to_ascii_lowercase().replace('-', "_")
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    for quote in ['"', '\''] {
        if value.len() >= 2 && value.starts_with(quote) && value.ends_with(quote) {
            return value[1..value.len() - 1].to_string();
        }
    }
    value.to_string()
}

fn list_field(
    frontmatter: &std::collections::HashMap<String, String>,
    keys: &[&str],
) -> Vec<String> {
    let Some(raw) = keys.iter().find_map(|key| frontmatter.get(*key)) else {
        return Vec::new();
    };
    let raw = raw.trim();
    let inner = raw
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(raw);
    inner
        .split(',')
        .map(unquote)
        .map(|item| item.trim().to_string())
        .filter(|item| !item.is_empty())
        .collect()
}

fn first_heading(body: &str) -> Option<String> {
    body.lines()
        .find_map(|line| line.trim().strip_prefix('#').map(str::trim))
        .filter(|heading| !heading.is_empty())
        .map(str::to_string)
}

/// The directory a local installation keeps its cognition packages in.
pub fn cognition_package_root(data_dir: &Path) -> PathBuf {
    data_dir.join("cognition")
}

/// Install every authored cognition entry under one directory.
///
/// Every `*.md` file under `package_root` parses as one authored unit entry
/// (frontmatter plus body) and installs into the same installation authority.
/// Entries that fail to parse fail the scan instead of silently skipping, so
/// an unreadable package can never masquerade as an installed unit.
pub fn install_dir(catalog: &CognitionCatalog, package_root: &Path) -> Result<Vec<String>> {
    let mut installed = Vec::new();
    if !package_root.is_dir() {
        return Ok(installed);
    }
    let mut entries: Vec<PathBuf> = Vec::new();
    let mut stack = vec![package_root.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(read) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in read.filter_map(|entry| entry.ok()) {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().is_some_and(|extension| extension == "md") {
                entries.push(path);
            }
        }
    }
    entries.sort();
    for entry in entries {
        let content = std::fs::read_to_string(&entry)
            .with_context(|| format!("cannot read cognition entry {}", entry.display()))?;
        let package = parse_cognition_entry(&content, &entry)?;
        catalog.install(&package, package_root)?;
        installed.push(format!("{}@{}", package.unit_id, package.revision));
    }
    Ok(installed)
}

impl CognitionProjection for CognitionCatalog {
    fn disclosure_at(&self, step_no: u64) -> Result<Option<String>, String> {
        self.disclosure_at(step_no)
            .map(Some)
            .map_err(|error| format!("{error:#}"))
    }

    fn metapackages(&self) -> Result<Vec<CognitionMetapackageProjection>, String> {
        let units = self.units().map_err(|error| format!("{error:#}"))?;
        Ok(units
            .into_iter()
            .filter(|unit| unit.is_metapackage() && unit.state != CognitionState::Superseded)
            .map(|unit| CognitionMetapackageProjection {
                unit_id: unit.unit_id,
                revision: unit.revision,
                artifact_digest: unit.artifact_digest,
                state: unit.state.as_str().to_string(),
                enabled: unit.enabled,
                capability_card: unit.capability_card,
                adoption: unit.adoption.map(|adoption| CognitionAdoptionProjection {
                    stated_confidence: adoption.stated_confidence(),
                    decision: adoption.decision,
                    method: adoption.method,
                    evidence_verified: adoption.evidence_verified,
                    empirical: adoption.empirical,
                    measurement: adoption.measurement,
                }),
                dependencies: unit
                    .dependencies
                    .into_iter()
                    .map(|dependency| CognitionDependencyProjection {
                        edge_id: dependency.edge_id,
                        strength: dependency.strength,
                        status: dependency.status,
                        selected_unit_id: dependency.selected_unit_id,
                        selected_revision: dependency.selected_revision,
                        selected_artifact_digest: dependency.selected_artifact_digest,
                        reason: dependency.reason,
                    })
                    .collect(),
            })
            .collect())
    }

    fn render_index(&self, call: CognitionCall) -> Result<Option<String>, String> {
        self.render_index(Some(call))
            .map(Some)
            .map_err(|error| format!("{error:#}"))
    }
}

impl Service for CognitionCatalog {
    const NAME: &'static str = "shenko.cognition.catalog";
}

/// Publishes the one catalog so any plugin — including a finite child's
/// handler — finds the same installed material by name.
///
/// Publishing does not grant anything: a reader still has to be able to make
/// the call the index names, and the index says so when it cannot.
pub struct CognitionCatalogHost;

impl Plugin for CognitionCatalogHost {
    type Config = Arc<CognitionCatalog>;
    type Input = Arc<CognitionCatalog>;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("cognition-catalog-host")
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let _publication = ctx.provide(Arc::clone(input)).map_err(std::io::Error::other)?;
        let projection = Arc::clone(input) as Arc<dyn CognitionProjection>;
        let _projection = ctx
            .provide(Arc::new(CognitionProjectionHandle(projection)))
            .map_err(std::io::Error::other)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::perception::{
        INSTALLATION_UNITS, INSTALLATION_UNITS_SOURCE, INSTALLATION_UNITS_TARGET,
        PerceptionFact, PerceptionObserver, PerceptionPerspective,
    };

    /// A source that answers with one prepared fact.
    struct Fixed(PerceptionFact);

    impl PerceptionObserver for Fixed {
        fn observe(&self) -> Result<PerceptionFact> {
            Ok(self.0.clone())
        }
    }

    fn package(unit_id: &str, kind: UnitKind) -> CognitionPackage {
        CognitionPackage {
            unit_id: unit_id.into(),
            kind,
            revision: "0.1.0".into(),
            title: "fixture".into(),
            capability_card: "fixture card".into(),
            why: Some("a fixture unit for the projection".into()),
            cues: vec![],
            negative_cues: vec![],
            applicability: None,
            knowledge: vec![],
            provenance_refs: vec![],
            learning: None,
            supersedes: vec![],
            provides: vec![],
            dependencies: vec![],
            body: "FIXTURE-BODY-MUST-NOT-BE-DISCLOSED".into(),
            entry_text: "---\nid: fixture\n---\nFIXTURE-BODY-MUST-NOT-BE-DISCLOSED".into(),
            enabled: true,
        }
    }

    /// A real installation authority with one installed unit.
    fn installed(unit_id: &str, kind: UnitKind) -> Arc<CognitionCatalog> {
        let dir = std::env::temp_dir().join(format!("shenko-cognition-{}", uuid::Uuid::new_v4()));
        let root = dir.join("cognition");
        std::fs::create_dir_all(&root).unwrap();
        let node = Arc::new(Mutex::new(shenko_node::Node::open(&dir.join("node")).unwrap()));
        let catalog = Arc::new(CognitionCatalog::new(node));
        catalog.install(&package(unit_id, kind), &root).unwrap();
        catalog
    }

    fn card(catalog: &CognitionCatalog, unit_id: &str) -> CognitionCard {
        catalog
            .cards()
            .unwrap()
            .into_iter()
            .find(|card| card.unit_id == unit_id)
            .unwrap_or_else(|| panic!("unit '{unit_id}' has no card"))
    }

    #[test]
    fn the_shipped_installation_unit_observes_this_nodes_installation() {
        let catalog = installed(INSTALLATION_UNITS, UnitKind::Perception);
        assert!(matches!(card(&catalog, INSTALLATION_UNITS).perception,
            Some(PerceptionStatus::Unknown { .. })));
        crate::perception::bind_builtin_perception_sources(
            Arc::clone(catalog.node()), catalog.perception()).unwrap();
        let card = card(&catalog, INSTALLATION_UNITS);
        let Some(PerceptionStatus::Observed { fact }) = card.perception else {
            panic!("the shipped source did not produce a fact")
        };
        assert_eq!(fact.binding.unit_id, INSTALLATION_UNITS);
        assert_eq!(fact.source, INSTALLATION_UNITS_SOURCE);
        assert_eq!(fact.target, INSTALLATION_UNITS_TARGET);
        assert!(fact.summary.contains("认知单元"), "{}", fact.summary);
        // The observation is archived against the exact installed version, so
        // it outlives the definition and can be cited later.
        let archived = catalog.observations(INSTALLATION_UNITS).unwrap();
        assert!(archived.iter().any(|row| row.kind == "perception_observation" && row.bytes_held));
        // Only the card travels; the definition body is read on demand.
        let disclosure = catalog.disclosure().unwrap();
        assert!(disclosure.contains("观察："), "{disclosure}");
        assert!(!disclosure.contains("FIXTURE-BODY-MUST-NOT-BE-DISCLOSED"), "{disclosure}");
    }

    #[test]
    fn the_shipped_host_clock_unit_reports_this_hosts_time() {
        let catalog = installed(crate::perception::HOST_CLOCK, UnitKind::Perception);
        assert!(matches!(card(&catalog, crate::perception::HOST_CLOCK).perception,
            Some(PerceptionStatus::Unknown { .. })));
        crate::perception::bind_builtin_perception_sources(
            Arc::clone(catalog.node()), catalog.perception()).unwrap();
        let Some(PerceptionStatus::Observed { fact }) =
            card(&catalog, crate::perception::HOST_CLOCK).perception else {
            panic!("the shipped host-clock source did not produce a fact")
        };
        assert_eq!(fact.binding.unit_id, crate::perception::HOST_CLOCK);
        assert_eq!(fact.source, crate::perception::HOST_CLOCK_SOURCE);
        assert_eq!(fact.target, crate::perception::HOST_CLOCK_TARGET);
        // The reading must carry the offset, otherwise the same digits mean
        // different instants on two hosts.
        assert!(fact.summary.contains("UTC+") || fact.summary.contains("UTC-"),
            "{}", fact.summary);
        assert!(fact.evidence_digest.is_some());
    }

    #[test]
    fn the_shipped_runtime_environment_unit_renders_host_wasi_and_microvm_facts() {
        use crate::perception::{
            RUNTIME_ENVIRONMENT, RUNTIME_ENVIRONMENT_SOURCE, RUNTIME_ENVIRONMENT_TARGET,
            RuntimeEnvironmentSnapshot, render_runtime_environment_summary,
        };
        let without_microvm = render_runtime_environment_summary(&RuntimeEnvironmentSnapshot {
            hostname: Some("fictional-node-01".into()),
            host_alias: Some("lab-box-a".into()),
            microvm_plugin_installed: false,
        });
        assert!(without_microvm.contains("fictional-node-01"), "{without_microvm}");
        assert!(without_microvm.contains("lab-box-a"), "{without_microvm}");
        assert!(without_microvm.contains("WASI /home"), "{without_microvm}");
        assert!(!without_microvm.contains("microvm.status"), "{without_microvm}");

        let with_microvm = render_runtime_environment_summary(&RuntimeEnvironmentSnapshot {
            hostname: Some("fictional-node-01".into()),
            host_alias: Some("fictional-node-01".into()),
            microvm_plugin_installed: true,
        });
        assert!(with_microvm.contains("fictional-node-01"), "{with_microvm}");
        assert!(!with_microvm.contains("别名："), "identical alias should not duplicate: {with_microvm}");
        assert!(with_microvm.contains("guest VM") && with_microvm.contains("microvm.status"), "{with_microvm}");

        let catalog = installed(RUNTIME_ENVIRONMENT, UnitKind::Perception);
        assert!(matches!(card(&catalog, RUNTIME_ENVIRONMENT).perception,
            Some(PerceptionStatus::Unknown { .. })));
        crate::perception::bind_builtin_perception_sources(
            Arc::clone(catalog.node()), catalog.perception()).unwrap();
        let Some(PerceptionStatus::Observed { fact }) =
            card(&catalog, RUNTIME_ENVIRONMENT).perception else {
            panic!("the shipped runtime-environment source did not produce a fact")
        };
        assert_eq!(fact.binding.unit_id, RUNTIME_ENVIRONMENT);
        assert_eq!(fact.source, RUNTIME_ENVIRONMENT_SOURCE);
        assert_eq!(fact.target, RUNTIME_ENVIRONMENT_TARGET);
        assert!(fact.summary.contains("WASI /home"), "{}", fact.summary);
        assert!(fact.evidence_digest.is_some());

        // Disabling the unit removes it from active cards and retires its built-in source.
        catalog
            .node()
            .lock()
            .handle_unit_request(UnitRequest::SetEnabled {
                unit_id: RUNTIME_ENVIRONMENT.into(),
                enabled: false,
            })
            .unwrap();
        crate::perception::reconcile_builtin_perception_sources(
            catalog.node(),
            catalog.perception(),
        )
        .unwrap();
        assert!(
            !catalog.cards().unwrap().iter().any(|c| c.unit_id == RUNTIME_ENVIRONMENT),
            "disabled perception.runtime-environment must not appear in active cards"
        );
    }

    #[test]
    fn a_perception_card_reports_the_fact_or_its_absence() {
        let catalog = installed("test.perception", UnitKind::Perception);
        let unknown = card(&catalog, "test.perception");
        let Some(PerceptionStatus::Unknown { .. }) = unknown.perception else {
            panic!("reading a definition must not fabricate a fact")
        };
        let binding = PerceptionBinding {
            unit_id: "test.perception".into(),
            revision: unknown.revision.clone(),
            artifact_digest: unknown.artifact_digest.clone(),
        };
        catalog
            .perception()
            .bind(
                binding.clone(),
                Arc::new(Fixed(PerceptionFact {
                    binding: binding.clone(),
                    source: "test:probe".into(),
                    target: "connection.fixture".into(),
                    observed_at: "2026-11-05T00:00:00Z".into(),
                    valid_until: None,
                    summary: "连接 X 的 WebSocket 已关闭".into(),
                    evidence_digest: None,
                    perspective: Some(PerceptionPerspective::Own),
                })),
            )
            .unwrap();
        assert!(matches!(card(&catalog, "test.perception").perception,
            Some(PerceptionStatus::Unknown { .. })));
        catalog.perception().observe(&binding);
        let observed = card(&catalog, "test.perception");
        let Some(PerceptionStatus::Observed { fact }) = observed.perception else {
            panic!("a bound source that answered is an observation")
        };
        assert_eq!(fact.source, "test:probe");
        assert_eq!(fact.target, "connection.fixture");
    }

    #[test]
    fn each_reader_is_told_only_the_calls_it_can_make() {
        let catalog = installed("test.awareness", UnitKind::Awareness);
        let delegate = catalog.render_index(Some(CognitionCall::Delegate)).unwrap();
        assert!(delegate.contains("[delegate:cognition.unit.read:1]"), "{delegate}");
        let tool = catalog.render_index(Some(CognitionCall::Tool { read: true, list: false })).unwrap();
        assert!(tool.contains("工具 cognition.unit.read v1"), "{tool}");
        assert!(!tool.contains("[delegate:"), "{tool}");
        let index_only =
            catalog.render_index(Some(CognitionCall::Tool { read: false, list: true })).unwrap();
        assert!(!index_only.contains(READ_TOOL), "{index_only}");
        assert!(index_only.contains("本轮没有读取正文的手段"), "{index_only}");
        // A reader with no granted call still learns what is installed.
        let directory = catalog.render_index(None).unwrap();
        assert!(directory.contains("fixture card"), "{directory}");
        assert!(!directory.contains(READ_TOOL), "{directory}");
        assert!(!directory.contains(LIST_TOOL), "{directory}");
        let root = std::env::temp_dir().join(format!("shenko-rotation-{}", uuid::Uuid::new_v4()));
        for i in 0..24 {
            catalog.install(&package(&format!("test.rotation.{i:02}"), UnitKind::Awareness), &root).unwrap();
        }
        let cards = catalog.cards().unwrap();
        let last = &cards[cards.len() - 1].unit_id;
        let first = catalog.disclosure_at(0).unwrap();
        let rotated = catalog.disclosure_at((cards.len() - 1) as u64).unwrap();
        assert!(first.len() <= MAX_INDEX_BYTES && rotated.len() <= MAX_INDEX_BYTES);
        assert!(!first.contains(last), "fixture must exceed the first disclosure page");
        assert!(rotated.contains(last), "rotation must expose the formerly hidden card");
        assert_eq!(rotated, catalog.disclosure_at((cards.len() - 1) as u64).unwrap());
        assert!(rotated.contains(&format!("起点 {}", cards.len() - 1)));
    }

    #[test]
    fn constitution_chapters_preserve_full_body_over_16kib() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "shenko-constitution-full-body-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir)?;
        let node = Arc::new(Mutex::new(Node::open(&dir.join("node"))?));
        let catalog = CognitionCatalog::new(node);

        let repeated =
            "这是一段用于验证完整宪法章节超过十六千字节时不会被静默截断的正文。\n".repeat(260);
        let tail_marker = "CONSTITUTION_TAIL_MARKER_END_OF_CHAPTER";
        let full_body = format!("{repeated}{tail_marker}");
        assert!(
            full_body.len() > MAX_BODY_BYTES,
            "fixture body ({} bytes) must exceed MAX_BODY_BYTES ({MAX_BODY_BYTES})",
            full_body.len()
        );
        let entry = format!(
            "---\nid: constitution.99-long-chapter\nversion: 0.2.0\nkind: awareness\ntitle: 扩展宪法章\ncapability_card: 超过 16 KiB 的修订章节。\nprovides: [\"{CAP_SUBJECT_CONSTITUTION}\"]\n---\n\n{full_body}\n"
        );
        assert!(entry.len() <= MAX_ENTRY_BYTES);
        let pkg = parse_cognition_entry(&entry, Path::new("99-long-chapter.md"))?;
        catalog.install(&pkg, &dir.join("cognition"))?;

        let chapters = catalog.constitution_chapters()?;
        assert_eq!(chapters.len(), 1);
        assert_eq!(chapters[0].unit_id, "constitution.99-long-chapter");
        assert_eq!(chapters[0].body, full_body);
        assert!(chapters[0].body.ends_with(tail_marker));

        // Tool-facing `read()` retains its 16 KiB MAX_BODY_BYTES bound.
        let tool_read = catalog.read("constitution.99-long-chapter", "0.2.0")?;
        assert!(tool_read.body_truncated);
        assert!(tool_read.body.len() <= MAX_BODY_BYTES);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn reading_the_room_seed_parses_and_installs_cleanly() -> Result<()> {
        let pkg = seed_packages()?
            .into_iter()
            .find(|unit| unit.unit_id == "awareness.reading-the-room")
            .expect("awareness.reading-the-room must be shipped in seed_packages()");
        assert_eq!(pkg.revision, "0.2.0");
        assert_eq!(pkg.kind, UnitKind::Awareness);
        assert!(pkg.enabled);
        assert!(
            pkg.provides
                .iter()
                .any(|cap| cap == CAP_COGNITION_DISCLOSURE_PINNED),
            "awareness.reading-the-room should declare {CAP_COGNITION_DISCLOSURE_PINNED}"
        );
        assert!(
            pkg.capability_card.len() <= MAX_CARD_BYTES,
            "capability_card ({} bytes) should stay within MAX_CARD_BYTES ({MAX_CARD_BYTES})",
            pkg.capability_card.len()
        );
        assert!(pkg.provenance_refs.iter().any(|p| p == "docs/specs/cognition-units.md#reading-the-room-20261229"));
        assert!(!pkg.capability_card.trim().is_empty());
        assert!(!pkg.cues.is_empty());
        assert!(!pkg.negative_cues.is_empty());
        assert!(!pkg.body.trim().is_empty());

        let dir = std::env::temp_dir().join(format!(
            "shenko-reading-the-room-seed-{}",
            uuid::Uuid::new_v4()
        ));
        let root = dir.join("cognition");
        std::fs::create_dir_all(&root)?;
        let node = Arc::new(Mutex::new(Node::open(&dir.join("node"))?));
        let catalog = CognitionCatalog::new(node);
        catalog.install(&pkg, &root)?;

        let installed = catalog
            .units()?
            .into_iter()
            .find(|unit| unit.unit_id == "awareness.reading-the-room")
            .expect("installed unit should be discoverable");
        assert!(installed.enabled);
        assert_eq!(installed.revision, "0.2.0");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn pinned_disclosure_survives_rotation_respects_disable_and_never_starves_rotating_pool()
    -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "shenko-pinned-disclosure-{}",
            uuid::Uuid::new_v4()
        ));
        let root = dir.join("cognition");
        std::fs::create_dir_all(&root)?;
        let node = Arc::new(Mutex::new(Node::open(&dir.join("node"))?));
        let catalog = CognitionCatalog::new(node);

        // Install a realistic 26-unit catalog (including pinned reading-the-room
        // plus one custom plugin-agnostic pinned unit).
        for pkg in seed_packages()? {
            catalog.install(&pkg, &root)?;
        }
        for i in 0..11 {
            let mut filler = package(&format!("test.filler.{i:02}"), UnitKind::Awareness);
            filler.capability_card = format!("日常参考卡片第 {i:02} 号，用来模拟 26 单元轮转目录。");
            catalog.install(&filler, &root)?;
        }
        assert!(catalog.cards()?.len() >= 26);

        // Across every rotation step, pinned reading-the-room appears once at the
        // front, strict MAX_INDEX_BYTES holds, and rotating cards still advance.
        let mut rotating_seen = std::collections::HashSet::new();
        for step in 0..30_u64 {
            let text = catalog.disclosure_at(step)?;
            assert!(text.len() <= MAX_INDEX_BYTES, "step {step} exceeded MAX_INDEX_BYTES: {}", text.len());
            assert_eq!(
                text.matches("- awareness.reading-the-room@0.2.0 ").count(),
                1,
                "step {step} must disclose pinned unit exactly once: {text}"
            );
            assert!(text.contains("其中常驻 1 个"), "step {step} footer missing pinned count: {text}");
            for line in text.lines() {
                if let Some(rest) = line.strip_prefix("- test.filler.")
                    && let Some(id) = rest.split('@').next()
                {
                    rotating_seen.insert(id.to_owned());
                }
            }
        }
        assert_eq!(
            rotating_seen.len(),
            11,
            "pinned disclosure must not starve rotating units; saw {rotating_seen:?}"
        );

        // Disabling the pinned unit removes it immediately from disclosure.
        catalog.set_enabled("awareness.reading-the-room", false)?;
        for step in [0_u64, 5, 17] {
            let text = catalog.disclosure_at(step)?;
            assert!(!text.contains("awareness.reading-the-room"), "disabled unit must not appear: {text}");
            assert!(!text.contains("其中常驻"), "no pinned units should remain: {text}");
        }

        // Any other unit declaring the generic contract is pinned without
        // hardcoding its unit_id; removing the declaration returns it to rotation.
        let custom_pinned = parse_cognition_entry(
            "---\nid: awareness.custom-pinned\nversion: 0.1.0\nkind: awareness\ncapability_card: 自定义常驻视角。\nprovides: [\"cap.cognition.disclosure.pinned\"]\n---\n自定义正文。\n",
            Path::new("custom-pinned.md"),
        )?;
        catalog.install(&custom_pinned, &root)?;
        for step in [0_u64, 7, 19] {
            let text = catalog.disclosure_at(step)?;
            assert!(text.contains("- awareness.custom-pinned@0.1.0 "), "custom pinned unit missing at step {step}");
        }
        let custom_unpinned = parse_cognition_entry(
            "---\nid: awareness.custom-pinned\nversion: 0.2.0\nkind: awareness\ncapability_card: 取消常驻后的普通视角。\n---\n自定义正文 v2。\n",
            Path::new("custom-pinned.md"),
        )?;
        catalog.install(&custom_unpinned, &root)?;
        let mut absent_on_some_step = false;
        for step in 0..26_u64 {
            let text = catalog.disclosure_at(step)?;
            assert!(!text.contains("其中常驻"));
            if !text.contains("- awareness.custom-pinned@0.2.0 ") {
                absent_on_some_step = true;
                break;
            }
        }
        assert!(absent_on_some_step, "removing pinned declaration must return unit to cyclic rotation");

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn retired_seeds_match_exact_shipped_digests_and_preserve_custom_revisions() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "shenko-retired-seeds-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir)?;
        let node = Arc::new(Mutex::new(Node::open(&dir.join("node"))?));
        let catalog = CognitionCatalog::new(node);
        let root = dir.join("cognition");

        let old_child = parse_cognition_entry(
            include_str!("../retired-seeds/child-frame-0.2.0.txt"),
            Path::new("seed-awareness/subject-child-frame/AWARENESS.md"),
        )?;
        let old_idle = parse_cognition_entry(
            include_str!("../retired-seeds/idle-0.3.0.txt"),
            Path::new("seed-awareness/idle-perception/AWARENESS.md"),
        )?;
        let old_own_time = parse_cognition_entry(
            include_str!("../retired-seeds/own-time-0.1.0.txt"),
            Path::new("seed-awareness/own-time/AWARENESS.md"),
        )?;
        catalog.install(&old_child, &root)?;
        catalog.install(&old_idle, &root)?;
        catalog.install(&old_own_time, &root)?;

        let installed: std::collections::HashMap<_, _> = catalog
            .units()?
            .into_iter()
            .map(|u| (u.unit_id.clone(), u))
            .collect();
        assert!(is_retired_seed(&installed["subject.child-frame"]));
        assert!(is_retired_seed(&installed["subject.idle"]));
        assert!(is_retired_seed(&installed["awareness.own-time"]));

        // Upgrade retired seeds to the shipped 0.3.0 / 0.4.0 / 0.2.0 revisions.
        for pkg in seed_packages()? {
            if matches!(
                pkg.unit_id.as_str(),
                "subject.child-frame" | "subject.idle" | "awareness.own-time"
            ) {
                catalog.install(&pkg, &root)?;
            }
        }
        let upgraded: std::collections::HashMap<_, _> = catalog
            .units()?
            .into_iter()
            .map(|u| (u.unit_id.clone(), u))
            .collect();
        assert_eq!(upgraded["subject.child-frame"].revision, "0.3.0");
        assert_eq!(upgraded["subject.idle"].revision, "0.4.0");
        assert_eq!(upgraded["awareness.own-time"].revision, "0.2.0");
        assert!(!is_retired_seed(&upgraded["subject.child-frame"]));
        assert!(!is_retired_seed(&upgraded["subject.idle"]));
        assert!(!is_retired_seed(&upgraded["awareness.own-time"]));

        // Same version with custom body must NOT be treated as retired.
        let custom_child = parse_cognition_entry(
            "---\nid: subject.child-frame\nversion: 0.2.0\nkind: awareness\ncapability_card: custom\nprovides: [cap.child-role-frame]\n---\n自定义 child 说明。\n",
            Path::new("seed-awareness/subject-child-frame/AWARENESS.md"),
        )?;
        let custom_idle = parse_cognition_entry(
            "---\nid: subject.idle\nversion: 0.3.0\nkind: awareness\ncapability_card: custom\nprovides: [cap.idle-perception]\n---\n自定义空闲提醒。\n",
            Path::new("seed-awareness/idle-perception/AWARENESS.md"),
        )?;
        catalog.install(&custom_child, &root)?;
        catalog.install(&custom_idle, &root)?;
        let custom: std::collections::HashMap<_, _> = catalog
            .units()?
            .into_iter()
            .map(|u| (u.unit_id.clone(), u))
            .collect();
        assert!(!is_retired_seed(&custom["subject.child-frame"]));
        assert!(!is_retired_seed(&custom["subject.idle"]));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
