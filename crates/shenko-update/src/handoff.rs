//! The activation coordinator.
//!
//! One `UpdateService` owns the hand-over state machine of one subject:
//!
//! ```text
//! prepared → copying → catch_up → smoke → handoff → activated → observing → retired
//! ```
//!
//! Every step is a real, inspectable change:
//!
//! * **prepared** — the request is validated and the activation record is
//!   created in the live ledger.
//! * **copying** — the candidate gets its own state copy, taken with the
//!   SQLite backup API.
//! * **catch_up** — the candidate imports the facts committed after the
//!   copy.
//! * **smoke** — the candidate program actually starts against its own copy
//!   and reports readiness. A failed or absent report is an error that stops
//!   the preparation: no activation record is created for it. The swap still
//!   re-reads the sealed report before quiescing, so a record whose saved
//!   evidence failed or is missing can never replace the working runtime.
//! * **handoff** — the subject pauses at a boundary, the participants release
//!   their resources, the candidate imports the final watermark and the
//!   selector swaps in one ledger transaction.
//! * **observing / retired** — the old closure is watched, then retired while
//!   the new facts it may still produce stay importable.
//!
//! A rollback is a new activation back to the previous generation, never a
//! phase: the new generation's facts are imported into the old copy before
//! the selector swaps back, so no fact is lost.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

use shenko_store::{Store, StorePublication};
use shenko_store::runtime_boundary::{SubjectQuiesce, SubjectQuiesceState};
use shenko_types::activation::{
    ActivationOrigin, ActivationPhase, ActivationRecord, ActivationSelector, PrimaryClaim,
    RouteAuthority,
};
use shenko_types::commit::CommitRef;
use shenko_types::error::ShenkoError;
use shenko_types::ids::{ControllerEpoch, EntityId, RecordRevision, RuntimeGeneration};
use shenko_types::installation::{InstallationDomain, InstallationPermit};
use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionRef};
use shenko_types::subject::{SubjectBranchHead, SubjectMode, SubjectStep};

use crate::build::{BuildOutcome, BuildProvider};
use crate::migration::{self, ImportReport};
use crate::slots::{self, AbSlot, SlotLayout, SLOT_DB_FILENAME};
use crate::smoke::{self, SmokeReport};

macro_rules! bail {
    ($($arg:tt)*) => { return Err(anyhow::anyhow!($($arg)*).into()) };
}
macro_rules! ensure {
    ($condition:expr, $($arg:tt)*) => {
        if !$condition { bail!($($arg)*); }
    };
}

/// What one participant actually did while quiescing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffParticipantReceipt {
    pub participant: String,
    /// The concrete resources that were stopped, e.g. process identities.
    /// An empty list is an honest receipt: it means nothing was running.
    pub stopped: Vec<String>,
    pub details: serde_json::Value,
}

/// A component whose resources must not survive a generation switch.
#[async_trait::async_trait]
pub trait HandoffParticipant: Send + Sync {
    fn name(&self) -> &str;
    /// Stop admitting new work and release the resources bound to the old
    /// generation. The returned receipt names what was actually stopped.
    async fn quiesce(&self) -> anyhow::Result<HandoffParticipantReceipt>;
    /// The activation was abandoned before the selector swap: the old
    /// generation continues and may take the resources back.
    async fn resume(&self) -> anyhow::Result<()>;
}

/// Where the committed primary claim comes from. Wired by the container
/// (the node domain) — never from model input. When no source is
/// configured, the hand-over records the single-node local profile
/// explicitly (`expected_primary_claim: None`).
pub trait PrimaryClaimSource: Send + Sync {
    fn committed_primary_claim(&self) -> Result<Option<PrimaryClaim>>;
    /// Explicit authority for an isolated local branch, never a global
    /// quorum claim. Absence of both bindings is not authority.
    fn local_branch_authority(&self) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }
    /// Re-read the real local authority while the original cutover permit
    /// excludes Node/Store writers. Implementations must borrow it, never
    /// reopen a writer that tries to acquire the same installation again.
    fn authority_snapshot_under(&self, _permit: &InstallationPermit) -> Result<serde_json::Value> {
        anyhow::bail!("authority source does not implement installation-reserved observation")
    }
}

/// The participants of a hand-over, in registration order.
pub struct HandoffParticipantRegistry {
    participants: parking_lot::Mutex<Vec<Arc<dyn HandoffParticipant>>>,
    inactive_owner_proven: bool,
    subject_driver_running: std::sync::atomic::AtomicBool,
}

impl Default for HandoffParticipantRegistry {
    fn default() -> Self {
        Self { participants: parking_lot::Mutex::new(Vec::new()), inactive_owner_proven: false,
            subject_driver_running: std::sync::atomic::AtomicBool::new(true) }
    }
}

impl HandoffParticipantRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// The caller must hold the installation's exclusive RuntimeOwner guard
    /// throughout this registry's use. Connection failure is not proof.
    pub fn for_exclusively_owned_stopped_installation() -> Self {
        Self { participants: parking_lot::Mutex::new(Vec::new()), inactive_owner_proven: true,
            subject_driver_running: std::sync::atomic::AtomicBool::new(false) }
    }

    /// The composition root knows whether it actually spawned the subject
    /// loop. Lack of a model is not evidence of a fictional running loop.
    pub fn bind_subject_driver(&self, running: bool) {
        self.subject_driver_running.store(running, std::sync::atomic::Ordering::Release);
    }

    /// Whether the caller really holds the installation's exclusive runtime
    /// owner. Connection failure is not proof, and neither is a name.
    pub fn exclusive_owner_proven(&self) -> bool {
        self.inactive_owner_proven
    }

    pub fn register(&self, participant: Arc<dyn HandoffParticipant>) {
        self.participants.lock().push(participant);
    }

    pub fn register_admission_barrier(&self, participant: Arc<dyn HandoffParticipant>) {
        self.participants.lock().insert(0, participant);
    }

    pub fn unregister(&self, name: &str) {
        self.participants.lock().retain(|participant| participant.name() != name);
    }

    pub async fn quiesce_all(&self) -> Result<Vec<HandoffParticipantReceipt>> {
        let participants: Vec<_> = self.participants.lock().clone();
        ensure!(!participants.is_empty() || self.inactive_owner_proven,
            "HANDOFF_UNBOUND: active runtime resource handles unavailable");
        let mut receipts = Vec::with_capacity(participants.len());
        for (index, participant) in participants.iter().enumerate() {
            match participant.quiesce().await {
                Ok(receipt) => receipts.push(receipt),
                Err(error) => {
                    let mut failures = Vec::new();
                    // The failing participant may already have released some
                    // resources: include it in compensating resume.
                    for released in participants[..=index].iter().rev() {
                        if let Err(error) = released.resume().await {
                            failures.push(format!("{}: {error:#}", released.name()));
                        }
                    }
                    bail!("participant {} failed to quiesce: {error:#}; resume failures: {failures:?}", participant.name());
                }
            }
        }
        Ok(receipts)
    }

    pub async fn resume_all(&self) -> Result<()> {
        let participants: Vec<_> = self.participants.lock().clone();
        let mut failures = Vec::new();
        for participant in participants.iter().rev() {
            if let Err(error) = participant.resume().await {
                failures.push(format!("{}: {error:#}", participant.name()));
            }
        }
        ensure!(failures.is_empty(), "handoff resume incomplete: {failures:?}");
        Ok(())
    }
}

/// Where a candidate artifact comes from.
#[derive(Debug, Clone, Serialize)]
pub enum CandidateSource {
    /// Build it with the configured build provider.
    Build {
        source_dir: PathBuf,
        profile: crate::build::BuildProfile,
        target: Option<String>,
        extra_args: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        probe_timeout_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        jobs: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target_dir: Option<PathBuf>,
    },
    /// Accept an artifact that was built elsewhere.
    Prebuilt { path: PathBuf },
}

/// One prepare request.
#[derive(Debug, Clone, Serialize)]
pub struct PrepareRequest {
    pub agent_id: EntityId,
    /// The generation the candidate becomes.
    pub generation: RuntimeGeneration,
    pub source: CandidateSource,
    /// The committed primary claim this hand-over is prepared under. It is
    /// re-read before the swap; a changed claim refuses the swap.
    pub primary_claim: Option<PrimaryClaim>,
}

/// The current activation state of a subject — read-only, deterministic.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivationStatus {
    pub selector: Option<ActivationSelector>,
    pub launch_receipt: Option<serde_json::Value>,
    pub open_activation: Option<ActivationRecord>,
    pub history: Vec<ActivationRecord>,
    pub live_slot: Option<String>,
    pub generations: Vec<String>,
}

/// What a recovery read found.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryReport {
    pub selector: Option<ActivationSelector>,
    pub open_activation: Option<ActivationRecord>,
    pub generations: Vec<String>,
    /// What a recovery cannot explain yet. Each entry names the exact
    /// missing prerequisite.
    pub missing: Vec<String>,
}

/// What a cold-start reconciliation of an interrupted hand-over found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReconciliationState {
    /// The subject has no paused boundary, or the pause is not an open
    /// hand-over. Nothing was changed.
    NothingToDo,
    /// The candidate selector already committed. The retired writer's
    /// mirror/fence publication was completed; it must never run again.
    SelectionCommitted,
    /// The selection never committed. This process is the same controller
    /// generation and resumed its own boundary: no new epoch, generation or
    /// second primary was created.
    ResumedSameController,
}

/// The durable answer to "was this pause an interrupted hand-over, and which
/// side owns it now?".
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffReconciliation {
    pub state: HandoffReconciliationState,
    pub agent_id: EntityId,
    /// The concrete observation behind the decision.
    pub reason: String,
    pub selector: Option<ActivationSelector>,
    pub activation_id: Option<EntityId>,
    pub activation_phase: Option<ActivationPhase>,
    pub request_id: Option<EntityId>,
    pub mode_before: SubjectMode,
    pub mode_after: Option<SubjectMode>,
    pub epoch: Option<ControllerEpoch>,
    pub generation: Option<RuntimeGeneration>,
    /// Whether the same controller really took its boundary back.
    pub resumed: bool,
    /// The sealed copy of this answer in the shared CAS.
    pub receipt_ref: Option<ObjectRef>,
}

/// The part of the live control transport's frozen request that a cold
/// reconciliation can verify. The exact command and helper digest belong to
/// the helper that was going to execute it.
#[derive(Debug, Deserialize)]
struct FrozenProcessHandoff {
    schema_version: u32,
    request_id: EntityId,
    agent_id: EntityId,
    installation_id: EntityId,
    source_selector: ActivationSelector,
    source_slot: PathBuf,
}

/// The outcome of an activate() or rollback() call.
#[derive(Debug, Clone)]
pub struct ActivationOutcome {
    pub record: ActivationRecord,
    pub selector: ActivationSelector,
    pub commit: CommitRef,
    pub fenced_head: SubjectBranchHead,
    pub participants: Vec<HandoffParticipantReceipt>,
}

/// The one update service of an installation.
pub struct UpdateService {
    /// The installation's data directory.
    data_dir: PathBuf,
    /// The live slot's directory. Its database is the live store's database.
    live_slot: PathBuf,
    /// The live store of the current generation.
    store: Arc<Store>,
    /// The shared content store of the installation.
    cas_dir: PathBuf,
    /// Components that must release their resources before the switch.
    participants: Arc<HandoffParticipantRegistry>,
    /// Where candidate artifacts come from.
    builder: Arc<dyn BuildProvider>,
    /// The node-committed primary claim, re-read before the swap.
    claim_source: Option<Arc<dyn PrimaryClaimSource>>,
    /// The subject's owned versioned-root chain. The controller
    /// owns its manifest and storage; an installation without the controller
    /// contract cannot roll the state root back and says so instead of
    /// pretending a file copy is one.
    root_chain: Option<Arc<dyn crate::rollback::RootChain>>,
    /// The mechanism that owns the external-effect ledger. Rollback reads it
    /// once so the appended node's receipt can say what was not undone.
    external_effects: Option<Arc<dyn crate::rollback::ExternalEffects>>,
}

/// The errors of the update service.
#[derive(Debug, thiserror::Error)]
pub enum UpdateError {
    #[error(transparent)]
    Build(#[from] crate::build::BuildError),
    #[error("{original}; retaining the build evidence also failed: {detail}")]
    BuildEvidence {
        #[source]
        original: Box<UpdateError>,
        detail: String,
    },
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("no activation selector; the launch must create the first one")]
    SelectorMissing,
    #[error("an activation is already open for this subject: {0}")]
    ActivationOpen(EntityId),
    #[error("activation {0} not found")]
    ActivationNotFound(EntityId),
    #[error("activation {0} is in phase {1:?}, expected {2:?}")]
    PhaseMismatch(EntityId, ActivationPhase, ActivationPhase),
    #[error("the subject did not pause before the hand-over deadline")]
    SubjectNotPaused,
    #[error("the migration left blocked units: {0:?}")]
    MigrationBlocked(Vec<String>),
    #[error("the primary claim changed between preparation and the swap")]
    PrimaryClaimChanged,
    #[error("the smoke launch failed the candidate: {0}")]
    SmokeFailed(String),
    #[error("the candidate store rejected the state: {0}")]
    CandidateStore(#[from] ShenkoError),
    #[error(transparent)]
    RootRollback(#[from] crate::rollback::RollbackError),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

pub type UpdateResult<T, E = UpdateError> = std::result::Result<T, E>;

struct PreparationEvidence<'a> {
    smoke: &'a SmokeReport,
    build: &'a ObjectRef,
}

#[derive(Deserialize)]
struct PreparedProgram {
    path: PathBuf,
    digest: Digest,
}

#[derive(Deserialize)]
struct PreparedRecoveryClosure {
    schema_version: u32,
    to_slot: PathBuf,
    to_artifact: PreparedProgram,
}

#[derive(Deserialize)]
struct PreparedStateCopy {
    schema_version: u32,
    generation: RuntimeGeneration,
    slot_dir: PathBuf,
    db_path: PathBuf,
}

impl UpdateService {
    /// Keep the reason a rollback commit failed, beside the other handoff
    /// records, without changing the error that is returned.
    fn record_rollback_step(&self, source: &ActivationRecord, record: &ActivationRecord,
        next: &ActivationSelector, step: &str, error: &dyn std::fmt::Display) {
        let path = self.data_dir.join(format!("rollback-step-{}-{step}-{}.json",
            record.activation_id, EntityId::new()));
        let payload = serde_json::json!({
            "step": step,
            "rollback_activation": record.activation_id,
            "rollback_of": source.activation_id,
            "intended_generation": next.generation.0,
            "intended_selector_revision": next.selector_revision,
            "intended_active_epoch": next.active_epoch,
            "error": error.to_string(),
        });
        if let Ok(bytes) = serde_json::to_vec(&payload) {
            let _ = std::fs::write(&path, bytes);
        }
    }

    pub fn new(
        data_dir: PathBuf,
        live_slot: PathBuf,
        store: Arc<Store>,
        participants: Arc<HandoffParticipantRegistry>,
        builder: Arc<dyn BuildProvider>,
    ) -> Self {
        let cas_dir = data_dir.join("cas");
        Self {
            data_dir,
            live_slot,
            store,
            cas_dir,
            participants,
            builder,
            claim_source: None,
            root_chain: None,
            external_effects: None,
        }
    }

    pub fn with_claim_source(mut self, source: Arc<dyn PrimaryClaimSource>) -> Self {
        self.claim_source = Some(source);
        self
    }

    /// Bind the subject's versioned-root chain.
    ///
    /// The chain is the controller's, not this crate's: nothing here defines a
    /// root manifest, selector or node layout. Wiring is additive, so an
    /// installation that has not adopted the controller contract keeps
    /// working and its root rollback refuses with the missing contract named.
    pub fn with_root_chain(mut self, chain: Arc<dyn crate::rollback::RootChain>) -> Self {
        self.root_chain = Some(chain);
        self
    }

    /// Bind the external-effect ledger read by root rollback.
    pub fn with_external_effects(mut self, effects: Arc<dyn crate::rollback::ExternalEffects>) -> Self {
        self.external_effects = Some(effects);
        self
    }

    /// The bound root chain, if the controller contract has been wired.
    pub fn root_chain(&self) -> Option<Arc<dyn crate::rollback::RootChain>> {
        self.root_chain.clone()
    }

    /// The bound external-effect ledger, if one is installed.
    pub fn external_effects(&self) -> Option<Arc<dyn crate::rollback::ExternalEffects>> {
        self.external_effects.clone()
    }

    /// The installation's shared Store.
    pub fn store(&self) -> &Store {
        &self.store
    }

    /// append-node rollback of the owned versioned root.
    ///
    /// This appends a new node whose content equals the selected historical
    /// node; it never rewinds, truncates or deletes the chain or the ledger
    /// log, and `agent_id` keeps its pre-switch value. External effects are
    /// reconciled and recorded as not undone.
    ///
    /// The selected *software generation* is untouched: that is
    /// [`UpdateService::rollback`], a different operation with its own record.
    pub fn rollback_root(
        &self,
        agent_id: EntityId,
        request: &crate::rollback::RollbackRequest,
    ) -> UpdateResult<crate::rollback::RollbackOutcome> {
        let chain = self.root_chain.as_ref().ok_or_else(|| {
            anyhow!(
                "ROOT_CHAIN_UNAVAILABLE: docs/specs/cognition-units.md#spec-51-4 state-root rollback needs the owned versioned-root \
                 controller contract (node select + append-node over one manifest covering home \
                 files, software slots, cognition selectors, WASM linear memory, execution stack \
                 and interpreter object graph); no chain is bound to this installation"
            )
        })?;
        let subject = self.store.get_existing_agent_id()?;
        ensure!(
            subject == Some(agent_id),
            "rollback subject {agent_id} is not this installation's subject"
        );
        let external = self.external_effects_reconciliation(agent_id);
        Ok(crate::rollback::append_rollback(
            &self.store,
            chain.as_ref(),
            request,
            external,
        )?)
    }

    /// What the effect ledger shows at rollback time.
    ///
    /// Without a ledger source the record says `Unobserved`: that is a gap in
    /// the evidence, never a claim that nothing was sent.
    fn external_effects_reconciliation(
        &self,
        agent_id: EntityId,
    ) -> crate::rollback::ExternalEffectReconciliation {
        use crate::rollback::ExternalEffectReconciliation as Reconciliation;
        match self.external_effects.as_ref() {
            Some(source) => match source.unreconciled(agent_id) {
                Ok(items) => Reconciliation::Observed { items },
                Err(error) => Reconciliation::Unobserved {
                    detail: format!(
                        "the external-effect ledger could not be read, so no effect is claimed \
                         undone and none is claimed absent: {error:#}"
                    ),
                },
            },
            None => Reconciliation::Unobserved {
                detail: "no external-effect ledger source is installed; this receipt neither \
                         claims that nothing left the process nor marks any effect undone"
                    .to_owned(),
            },
        }
    }

    pub fn current_primary_claim(&self) -> UpdateResult<Option<PrimaryClaim>> {
        let source = self.claim_source.as_ref().ok_or_else(|| anyhow!("AUTHORITY_UNBOUND"))?;
        Ok(source.committed_primary_claim()?)
    }

    /// Live phase ends here. The final watermark and selection are executed
    /// by a separate helper only AFTER it acquires the installation owner
    /// released by this runtime's actual process teardown.
    pub async fn quiesce_for_process_handoff(&self, activation_id: EntityId, request_id: EntityId,
        expected_selector_revision: u64) -> UpdateResult<()> {
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let mut record = self.store.activation_record(activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        let selected = self.store.activation_selector(record.agent_id)?.ok_or(UpdateError::SelectorMissing)?;
        ensure!(selected.selector_revision == expected_selector_revision, "selector revision changed before process handoff");
        self.authority_snapshot()?;
        self.quiesce_subject(record.agent_id, request_id, publication).await?;
        let receipts = match self.participants.quiesce_all().await {
            Ok(receipts) => receipts,
            Err(error) => {
                let resume = self.store.resume_subject_quiesce_under(record.agent_id, request_id, publication, None);
                bail!("resource quiesce failed: {error:#}; subject resume: {resume:?}");
            }
        };
        record.pending_operations_ref = Some(self.seal_json(&receipts, "activation", "process-handoff-resources")?);
        record.inference_allocations_ref = record.pending_operations_ref.clone();
        self.store.update_activation_record_under(&record, RecordRevision(record.record_revision), publication, None)?;
        Ok(())
    }

    pub async fn resume_process_handoff(&self, agent: EntityId, request_id: EntityId) -> UpdateResult<()> {
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let resources = self.participants.resume_all().await;
        let subject = self.store.resume_subject_quiesce_under(agent, request_id, publication, None);
        ensure!(resources.is_ok() && subject.is_ok(), "process handoff abort incomplete: resources={resources:?},subject={subject:?}");
        Ok(())
    }

    /// Whether this process really owns the installation's exclusive runtime
    /// lease. Only that proves no other local writer exists.
    pub fn exclusive_owner_proven(&self) -> bool {
        self.participants.exclusive_owner_proven()
    }

    /// Reconcile a subject boundary left behind by an interrupted hand-over.
    ///
    /// A live activate/rollback freezes its request, quiesces the subject and
    /// hands the final catch-up and the selector CAS to a finite helper. If
    /// that helper dies before the CAS — killed, crashed, or refused at spawn —
    /// the installation is left with a paused head, its open quiesce request
    /// and an open activation record, and the old side cannot take the boundary
    /// back on its own: the private request id only ever existed in the dead
    /// process and in its frozen file. The next owner of the installation
    /// therefore reconciles deterministically:
    ///
    /// * the caller must hold the exclusive `RuntimeOwner`, so no second local
    ///   writer and no still-waiting helper exists;
    /// * a committed selection is never undone: the retired writer is mirrored
    ///   and fenced instead, and the new generation owns the subject;
    /// * a paused head without its own durable boundary record is refused, not
    ///   guessed;
    /// * a pause that is not an open hand-over (an operator's `runtime pause`)
    ///   is left exactly as it is;
    /// * the resumed boundary keeps the same controller epoch and generation,
    ///   so no second primary and no duplicated dispatch appears;
    /// * the abandoned activation keeps its identity, its stopped-resource
    ///   receipts and the sealed reason it was abandoned.
    pub fn reconcile_interrupted_handoff(&self, agent_id: EntityId) -> UpdateResult<HandoffReconciliation> {
        ensure!(self.participants.exclusive_owner_proven(),
            "HANDOFF_OWNER_UNPROVEN: reconciling an interrupted hand-over needs the installation's exclusive runtime owner");
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let permit = InstallationDomain::open(&self.data_dir).map_err(anyhow::Error::from)?
            .acquire().map_err(anyhow::Error::from)?;
        let (head, _) = self.store.load_subject(agent_id).map_err(UpdateError::CandidateStore)?;
        let selector = self.store.activation_selector(agent_id).map_err(UpdateError::CandidateStore)?;
        let mut answer = HandoffReconciliation {
            state: HandoffReconciliationState::NothingToDo,
            agent_id,
            reason: String::new(),
            selector: selector.clone(),
            activation_id: None,
            activation_phase: None,
            request_id: None,
            mode_before: head.mode,
            mode_after: None,
            epoch: Some(head.controller_epoch),
            generation: Some(head.software_generation.clone()),
            resumed: false,
            receipt_ref: None,
        };
        if head.mode == SubjectMode::Active {
            answer.reason = "the subject has no paused boundary".to_string();
            return Ok(answer);
        }
        if head.mode != SubjectMode::Paused {
            // A `handoff` head is the retired, already-fenced writer of a
            // committed selection: reviving it would create a second primary.
            bail!("HANDOFF_NOT_RESUMABLE: the subject mode is {:?}; this copy is not the resumable controller", head.mode);
        }
        let request = self.store.open_subject_quiesce(agent_id)
            .map_err(UpdateError::CandidateStore)?
            .ok_or_else(|| anyhow!("PAUSED_BOUNDARY_UNBOUND: the paused head has no local quiesce record; explicit reconciliation required"))?;
        answer.request_id = Some(request.request_id);
        let activation = self.store.open_activation(agent_id).map_err(UpdateError::CandidateStore)?;
        // A crash can occur after the abandonment receipt and before the
        // same-boundary resume. Only that original receipt names a resumable
        // terminal record; an arbitrary old Abandoned activation does not.
        let activation = match activation {
            Some(activation) => Some(activation),
            None => self.abandoned_boundary_activation(agent_id, request.request_id)?,
        };
        let Some(activation) = activation else {
            // An explicit operator pause is a control state, not an
            // interrupted hand-over: only an explicit resume may end it.
            answer.reason = "the paused boundary is not an open hand-over".to_string();
            return Ok(answer);
        };
        answer.activation_id = Some(activation.activation_id);
        answer.activation_phase = Some(activation.phase);
        let selected = selector.clone().ok_or(UpdateError::SelectorMissing)?;
        ensure!(request.generation == head.software_generation && request.epoch == head.controller_epoch,
            "the paused boundary does not bind this head's generation/epoch");
        ensure!(activation.agent_id == agent_id && activation.from_generation == head.software_generation,
            "the open hand-over does not start from the paused generation");
        // The recorded source slot must be this installation's live slot. A
        // pre-slot installation is its own slot, so the data directory is the
        // same answer; a foreign slot is refused rather than resumed.
        let recorded_slot = self.state_slot(&activation.from_state_ref)?;
        ensure!(same_slot_path(&recorded_slot, &self.live_slot)
                || same_slot_path(&recorded_slot, &self.data_dir),
            "the open hand-over names another source slot; explicit reconciliation required");
        // The candidate's selector CAS is the linearization point. The old
        // process can die after it and before mirroring it here, so the local
        // selector alone cannot say "never committed": complete any
        // committed candidate first (a no-op when none committed), then read
        // the selector again.
        let selected = if selected.selector_revision == activation.expected_selector_revision {
            self.finish_committed_handoff_under(agent_id, publication, &permit)?;
            self.store.activation_selector(agent_id).map_err(UpdateError::CandidateStore)?
                .ok_or(UpdateError::SelectorMissing)?
        } else {
            selected
        };
        if selected.selector_revision > activation.expected_selector_revision {
            // The candidate CAS committed. Completion (mirror, fence, pointer)
            // is deterministic; the old writer is never resumed.
            self.finish_committed_handoff_under(agent_id, publication, &permit)?;
            let (head, _) = self.store.load_subject(agent_id).map_err(UpdateError::CandidateStore)?;
            ensure!(head.mode != SubjectMode::Paused,
                "the committed selection was completed but the retired writer is still paused");
            answer.state = HandoffReconciliationState::SelectionCommitted;
            answer.reason = "the selector committed before retirement; the retired writer is fenced and must not run".to_string();
            answer.mode_after = Some(head.mode);
            answer.epoch = Some(head.controller_epoch);
            answer.generation = Some(head.software_generation.clone());
            answer.activation_phase = self.store
                .activation_record(activation.activation_id)
                .map_err(UpdateError::CandidateStore)?
                .map(|record| record.phase);
            answer.selector = self.store.activation_selector(agent_id)
                .map_err(UpdateError::CandidateStore)?;
            let sealed = self.seal_json(&answer, "activation", "handoff-reconciliation")?;
            answer.receipt_ref = Some(sealed);
            return Ok(answer);
        }
        ensure!(selected.selector_revision == activation.expected_selector_revision,
            "the selector moved without committing this activation; explicit reconciliation required");
        ensure!(selected.generation == head.software_generation,
            "the selected generation does not own the paused head");
        self.verify_frozen_process_handoff(&activation, &selected, &request)?;

        // The same controller takes its own boundary back. `resume_subject_quiesce`
        // re-reads the head, the epoch, the generation and the planned successor
        // inside one transaction, so a boundary that moved in the meantime is
        // refused instead of resumed.
        let abandoned = if activation.phase == ActivationPhase::Abandoned { activation.clone() }
            else { self.abandon_interrupted_handoff(&activation, &request, publication, &permit)? };
        let resumed = self.store.resume_subject_quiesce_under(agent_id, request.request_id, publication, Some(&permit))
            .map_err(UpdateError::CandidateStore)?;
        ensure!(resumed.state == SubjectQuiesceState::Resumed,
            "the boundary resume did not commit; the paused subject must not be treated as active");
        let (head, _) = self.store.load_subject(agent_id).map_err(UpdateError::CandidateStore)?;
        ensure!(head.mode == SubjectMode::Active && head.controller_epoch == request.epoch
            && head.software_generation == request.generation,
            "the resumed controller is not the same generation/epoch");
        answer.state = HandoffReconciliationState::ResumedSameController;
        answer.reason = "the selection never committed; the same controller generation resumed its boundary".to_string();
        answer.mode_after = Some(head.mode);
        answer.epoch = Some(head.controller_epoch);
        answer.generation = Some(head.software_generation.clone());
        answer.activation_phase = Some(abandoned.phase);
        answer.resumed = true;
        let sealed = self.seal_json(&answer, "activation", "handoff-reconciliation")?;
        answer.receipt_ref = Some(sealed);
        tracing::warn!(
            activation_id = %activation.activation_id,
            request_id = %request.request_id,
            generation = %request.generation.0,
            "interrupted hand-over boundary resumed by the same controller generation"
        );
        Ok(answer)
    }

    /// Reconcile only when this process really owns the installation. A live
    /// runtime that still holds its participants must not decide this.
    pub fn reconcile_if_exclusive(&self, agent_id: EntityId) -> UpdateResult<Option<HandoffReconciliation>> {
        if !self.exclusive_owner_proven() {
            return Ok(None);
        }
        Ok(Some(self.reconcile_interrupted_handoff(agent_id)?))
    }

    /// Verify the frozen live-control request of an interrupted hand-over.
    ///
    /// The request is the only proof that this pause was this installation's
    /// own update and not some other control state. An offline activation has
    /// no frozen live request; its activation record, selector revision and
    /// boundary commit are the whole binding.
    fn verify_frozen_process_handoff(
        &self,
        activation: &ActivationRecord,
        selected: &ActivationSelector,
        request: &SubjectQuiesce,
    ) -> UpdateResult<()> {
        let closure_bytes = self.store.cas.read_object(&activation.recovery_closure_ref.digest)
            .map_err(anyhow::Error::from)?;
        ensure!(Digest::blake3(&closure_bytes) == activation.recovery_closure_ref.digest
                && closure_bytes.len() as u64 == activation.recovery_closure_ref.bytes,
            "the activation recovery closure does not match its reference");
        let closure: serde_json::Value = serde_json::from_slice(&closure_bytes)
            .map_err(anyhow::Error::from)?;
        let Some(reference) = closure.get("process_handoff_request_ref") else {
            return Ok(());
        };
        let object: ObjectRef = serde_json::from_value(reference.clone())
            .map_err(anyhow::Error::from)?;
        let bytes = self.store.cas.read_object(&object.digest).map_err(anyhow::Error::from)?;
        ensure!(Digest::blake3(&bytes) == object.digest && bytes.len() as u64 == object.bytes,
            "the frozen process hand-off request does not match its reference");
        let frozen: FrozenProcessHandoff = serde_json::from_slice(&bytes)
            .map_err(anyhow::Error::from)?;
        ensure!(frozen.schema_version == 1, "unsupported frozen process hand-off request");
        ensure!(frozen.request_id == request.request_id && frozen.agent_id == activation.agent_id,
            "the frozen process hand-off request is not this boundary");
        ensure!(frozen.installation_id
                == self.store.installation_id_for_subject(activation.agent_id)
                    .map_err(UpdateError::CandidateStore)?,
            "the frozen process hand-off request belongs to another installation");
        ensure!(&frozen.source_selector == selected,
            "the frozen process hand-off source selector is not the current selection");
        let live = slots::resolve_live_slot(&self.data_dir).ok().flatten()
            .unwrap_or_else(|| self.data_dir.clone());
        ensure!(same_slot_path(&frozen.source_slot, &live),
            "the frozen process hand-off source slot is not the live slot");
        Ok(())
    }

    /// Abandon an interrupted activation without destroying its history: the
    /// stopped-resource receipts, the cursors and the original identity stay.
    fn abandon_interrupted_handoff(
        &self,
        activation: &ActivationRecord,
        request: &SubjectQuiesce,
        publication: &StorePublication,
        permit: &InstallationPermit,
    ) -> UpdateResult<ActivationRecord> {
        ensure!(!activation.phase.is_terminal(),
            "the interrupted hand-over is already terminal in phase {:?}", activation.phase);
        let mut abandoned = activation.clone();
        abandoned.last_error_ref = Some(self.seal_json(
            &serde_json::json!({
                "state": "abandoned_before_selection",
                "reason": "the process hand-over never committed its selection; the same controller may reclaim its verified boundary",
                "activation_id": activation.activation_id,
                "request_id": request.request_id,
                "epoch": request.epoch,
                "generation": request.generation.0,
                "observed_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                "retained": {
                    "pending_operations_ref": activation.pending_operations_ref,
                    "inference_allocations_ref": activation.inference_allocations_ref,
                    "ingress_cursors_ref": activation.ingress_cursors_ref,
                    "evidence_cursors_ref": activation.evidence_cursors_ref,
                    "imported_through": activation.imported_through,
                },
            }),
            "activation",
            "handoff-reconciliation-failure",
        )?);
        abandoned.phase = ActivationPhase::Abandoned;
        self.store
            .update_activation_record_under(&abandoned, RecordRevision(abandoned.record_revision), publication, Some(permit))
            .map_err(UpdateError::CandidateStore)
    }

    fn abandoned_boundary_activation(&self, agent: EntityId, request: EntityId)
        -> UpdateResult<Option<ActivationRecord>> {
        let mut matching = Vec::new();
        for record in self.store.activation_records(agent)? {
            if record.phase != ActivationPhase::Abandoned { continue; }
            let Some(reference) = &record.last_error_ref else { continue; };
            let bytes = self.store.cas.read_object(&reference.digest).map_err(anyhow::Error::from)?;
            ensure!(Digest::blake3(&bytes) == reference.digest && bytes.len() as u64 == reference.bytes,
                "abandoned boundary receipt integrity differs");
            let evidence: serde_json::Value = serde_json::from_slice(&bytes).map_err(anyhow::Error::from)?;
            if evidence["state"] == "abandoned_before_selection"
                && evidence["request_id"] == serde_json::to_value(request).map_err(anyhow::Error::from)?
                && evidence["activation_id"] == serde_json::to_value(record.activation_id).map_err(anyhow::Error::from)? {
                matching.push(record);
            }
        }
        ensure!(matching.len() <= 1, "multiple abandonment receipts name this boundary");
        Ok(matching.pop())
    }

    /// The candidate program this activation will select, re-verified against
    /// its prepared artifact digest.
    ///
    /// It is checked before anything is quiesced and again immediately before
    /// the selector CAS: a candidate whose bytes changed or vanished between
    /// its smoke launch and its selection must never become the committed
    /// authority while the working runtime has already stopped.
    fn verified_candidate_program(&self, record: &ActivationRecord) -> UpdateResult<(PathBuf, Digest)> {
        let slot_dir = self.layout().slot_dir(&record.to_generation);
        let closure_bytes = self.store.cas.read_object(&record.recovery_closure_ref.digest)
            .map_err(anyhow::Error::from)?;
        ensure!(Digest::blake3(&closure_bytes) == record.recovery_closure_ref.digest
                && closure_bytes.len() as u64 == record.recovery_closure_ref.bytes,
            "the prepared recovery closure does not match its sealed reference");
        let prepared: PreparedRecoveryClosure = serde_json::from_slice(&closure_bytes)
            .context("the prepared recovery closure has no readable artifact binding")?;
        ensure!(prepared.schema_version == 1, "unsupported prepared recovery closure schema");
        let state_bytes = self.store.cas.read_object(&record.to_state_ref.digest)
            .map_err(anyhow::Error::from)?;
        ensure!(Digest::blake3(&state_bytes) == record.to_state_ref.digest
                && state_bytes.len() as u64 == record.to_state_ref.bytes,
            "the prepared state copy does not match its sealed reference");
        let state: PreparedStateCopy = serde_json::from_slice(&state_bytes)
            .context("the prepared state copy has no readable slot binding")?;
        ensure!(state.schema_version == 1, "unsupported prepared state-copy schema");
        ensure!(state.generation == record.to_generation
                && same_slot_path(&prepared.to_slot, &slot_dir)
                && same_slot_path(&state.slot_dir, &slot_dir)
                && same_slot_path(&state.db_path, &slot_dir.join(SLOT_DB_FILENAME)),
            "the sealed prepared artifact and state copy do not name this activation's generation and slot");

        let manifest = slots::read_slot_manifest(&slot_dir).map_err(anyhow::Error::from)?;
        ensure!(manifest.schema_version == slots::SlotManifest::SCHEMA_VERSION,
            "unsupported candidate slot manifest schema");
        ensure!(manifest.generation == record.to_generation.0,
            "the candidate slot manifest names generation {}, not this activation's target {}",
            manifest.generation, record.to_generation.0);
        // The manifest can change with the executable. Only the immutable
        // preparation receipt says which program the old smoke qualified.
        let resolve_program = |path: PathBuf| {
            if path.is_absolute() { path } else { slot_dir.join(path) }
        };
        let declared = resolve_program(PathBuf::from(
            manifest.artifact_path.context("candidate artifact path missing")?));
        let executable = resolve_program(prepared.to_artifact.path);
        ensure!(same_slot_path(&declared, &executable),
            "the candidate slot manifest does not name the sealed prepared artifact path");
        let digest = prepared.to_artifact.digest;
        ensure!(manifest.artifact_digest.as_ref() == Some(&digest),
            "the candidate slot manifest does not match the sealed prepared artifact digest");
        let bytes = std::fs::read(&executable)
            .with_context(|| format!("candidate executable {} is unreadable", executable.display()))?;
        ensure!(Digest::blake3(&bytes) == digest,
            "candidate executable {} does not match its prepared artifact digest", executable.display());
        Ok((executable, digest))
    }

    /// The retained rollback program this rollback will reinstate, re-verified
    /// against its immutable sealed closure and state copy.
    ///
    /// Checked both before quiescing the live generation and again under the
    /// installation permit immediately before `activate_successor_under`, so a
    /// tampered slot manifest or mutated retained binary can never quiesce the
    /// working runtime or receive selector authority.
    fn verified_rollback_program(
        &self,
        record: &ActivationRecord,
        previous_slot: &Path,
    ) -> UpdateResult<(PathBuf, Digest, serde_json::Value)> {
        let closure_bytes = self.store.cas.read_object(&record.recovery_closure_ref.digest)
            .map_err(anyhow::Error::from)?;
        ensure!(
            Digest::blake3(&closure_bytes) == record.recovery_closure_ref.digest
                && closure_bytes.len() as u64 == record.recovery_closure_ref.bytes,
            "the activation recovery closure does not match its sealed reference"
        );
        let closure: serde_json::Value = serde_json::from_slice(&closure_bytes)
            .context("the activation recovery closure is not readable JSON")?;
        ensure!(
            closure.get("schema_version").and_then(|value| value.as_u64()) == Some(1),
            "unsupported activation recovery closure schema"
        );

        let state_bytes = self.store.cas.read_object(&record.from_state_ref.digest)
            .map_err(anyhow::Error::from)?;
        ensure!(
            Digest::blake3(&state_bytes) == record.from_state_ref.digest
                && state_bytes.len() as u64 == record.from_state_ref.bytes,
            "the retained rollback state copy does not match its sealed reference"
        );
        let state: PreparedStateCopy = serde_json::from_slice(&state_bytes)
            .context("the retained rollback state copy has no readable slot binding")?;
        ensure!(state.schema_version == 1, "unsupported retained state-copy schema");
        ensure!(
            state.generation == record.from_generation
                && same_slot_path(&state.slot_dir, previous_slot)
                && same_slot_path(&state.db_path, &previous_slot.join(SLOT_DB_FILENAME)),
            "the sealed retained state copy does not name this activation's previous generation and slot"
        );
        let versions = self.data_dir.join("versions");
        ensure!(
            same_slot_path(previous_slot, &self.data_dir)
                || previous_slot
                    .parent()
                    .is_some_and(|parent| same_slot_path(parent, &versions)),
            "retained rollback slot is outside this installation's declared slot roots"
        );

        let manifest = slots::read_slot_manifest(previous_slot).map_err(anyhow::Error::from)?;
        ensure!(
            manifest.schema_version == slots::SlotManifest::SCHEMA_VERSION,
            "unsupported retained rollback slot manifest schema"
        );
        ensure!(
            manifest.generation == record.from_generation.0,
            "the retained slot manifest names generation {}, not rollback target {}",
            manifest.generation,
            record.from_generation.0
        );
        let resolve_program = |path: PathBuf| {
            if path.is_absolute() { path } else { previous_slot.join(path) }
        };
        let executable = resolve_program(PathBuf::from(
            manifest.artifact_path.context("retained rollback executable missing")?,
        ));
        let manifest_digest = manifest
            .artifact_digest
            .context("retained rollback digest missing")?;

        let matches_from_slot = closure
            .get("from_slot")
            .and_then(|value| value.as_str())
            .is_some_and(|from_slot| same_slot_path(Path::new(from_slot), previous_slot));
        let matches_to_slot = closure
            .get("to_slot")
            .and_then(|value| value.as_str())
            .is_some_and(|to_slot| same_slot_path(Path::new(to_slot), previous_slot));

        if closure.get("rollback_of").is_none() || matches_from_slot {
            if let Some(from_slot) = closure.get("from_slot").and_then(|value| value.as_str()) {
                ensure!(
                    same_slot_path(Path::new(from_slot), previous_slot),
                    "the sealed recovery closure from_slot does not match the rollback target slot"
                );
            }
            if let Some(from_artifact) = closure.get("from_artifact").filter(|value| !value.is_null()) {
                let route_ref: ObjectRef = serde_json::from_value(from_artifact.clone())
                    .context("the sealed recovery closure from_artifact reference is malformed")?;
                let route_bytes = self.store.cas.read_object(&route_ref.digest)
                    .map_err(anyhow::Error::from)?;
                ensure!(
                    Digest::blake3(&route_bytes) == route_ref.digest
                        && route_bytes.len() as u64 == route_ref.bytes,
                    "the sealed previous route authority does not match its CAS reference"
                );
                let from_route: RouteAuthority = serde_json::from_slice(&route_bytes)
                    .context("the sealed previous route authority is unreadable")?;
                ensure!(
                    from_route.schema_version == RouteAuthority::SCHEMA_VERSION
                        && from_route.agent_id == record.agent_id
                        && from_route.generation == record.from_generation,
                    "the sealed previous route authority does not bind this activation's previous generation"
                );
                ensure!(
                    manifest_digest == from_route.artifact_digest,
                    "the retained slot manifest digest does not match the sealed previous route authority"
                );
            }
        } else {
            ensure!(
                matches_to_slot || closure.get("to_slot").is_none(),
                "the sealed recovery closure to_slot does not match the rollback target slot"
            );
            if let Some(to_artifact) = closure.get("to_artifact").filter(|value| !value.is_null()) {
                let prepared: PreparedProgram = serde_json::from_value(to_artifact.clone())
                    .context("the sealed recovery closure to_artifact binding is malformed")?;
                ensure!(
                    manifest_digest == prepared.digest,
                    "the retained slot manifest digest does not match the sealed target artifact digest"
                );
            }
        }

        let bytes = std::fs::read(&executable).with_context(|| {
            format!("retained rollback executable {} is unreadable", executable.display())
        })?;
        ensure!(
            Digest::blake3(&bytes) == manifest_digest,
            "retained rollback executable {} does not match its verified digest",
            executable.display()
        );
        Ok((executable, manifest_digest, closure))
    }

    fn authority_snapshot(&self) -> UpdateResult<serde_json::Value> {
        let source = self.claim_source.as_ref()
            .ok_or_else(|| anyhow!("AUTHORITY_UNBOUND: runtime must bind its node or explicit local branch"))?;
        let claim = source.committed_primary_claim()?;
        let branch = source.local_branch_authority()?;
        ensure!(claim.is_some() || branch.is_some(), "AUTHORITY_UNAVAILABLE: neither committed primary nor local branch authority");
        Ok(serde_json::json!({"primary_claim": claim, "local_branch": branch}))
    }

    fn authority_snapshot_under(&self, permit: &InstallationPermit) -> UpdateResult<serde_json::Value> {
        permit.validate(&InstallationDomain::open(&self.data_dir).map_err(anyhow::Error::from)?)
            .map_err(anyhow::Error::from)?;
        let source = self.claim_source.as_ref().ok_or_else(|| anyhow!("AUTHORITY_UNBOUND"))?;
        let snapshot = source.authority_snapshot_under(permit)?;
        ensure!(snapshot.get("primary_claim").is_some_and(|value| !value.is_null())
            || snapshot.get("local_branch").is_some_and(|value| !value.is_null()),
            "AUTHORITY_UNAVAILABLE: neither committed primary nor local branch authority");
        Ok(snapshot)
    }

    fn check_primary_claim_under(&self, record: &ActivationRecord, permit: &InstallationPermit) -> UpdateResult<()> {
        let current = self.authority_snapshot_under(permit)?;
        let bytes = self.store.cas.read_object(&record.recovery_closure_ref.digest)
            .map_err(anyhow::Error::from)?;
        let closure: serde_json::Value = serde_json::from_slice(&bytes).map_err(anyhow::Error::from)?;
        if closure.get("authority") != Some(&current) {
            return Err(UpdateError::PrimaryClaimChanged);
        }
        Ok(())
    }

    /// Re-read the committed primary claim before the swap. A changed claim
    /// refuses the hand-over: participants and subject are resumed and the
    /// activation is recorded abandoned.
    async fn check_primary_claim(&self, record: &ActivationRecord, _request_id: EntityId) -> UpdateResult<()> {
        let now = self.authority_snapshot()?;
        let closure_bytes = self.store.cas.read_object(&record.recovery_closure_ref.digest)
            .map_err(anyhow::Error::from)?;
        let closure: serde_json::Value = serde_json::from_slice(&closure_bytes)
            .map_err(anyhow::Error::from)?;
        if closure.get("authority") == Some(&now) {
            return Ok(());
        }
        tracing::warn!(
            activation_id = %record.activation_id,
            "the committed primary claim changed; the hand-over is refused"
        );
        // The outer abort path rechecks the actual candidate selection under
        // the installation permit before resuming any original boundary.
        Err(UpdateError::PrimaryClaimChanged)
    }

    fn layout(&self) -> SlotLayout {
        SlotLayout::new(self.data_dir.clone())
    }

    fn live_slot_handle(&self, generation: &RuntimeGeneration) -> AbSlot {
        AbSlot {
            generation: generation.clone(),
            slot_dir: self.live_slot.clone(),
            db_path: self.live_slot.join(SLOT_DB_FILENAME),
            cas_dir: self.cas_dir.clone(),
            artifact_path: None,
            artifact_digest: None,
            is_active: true,
        }
    }

    fn seal_json(
        &self,
        value: &impl Serialize,
        namespace: &str,
        codec_name: &str,
    ) -> UpdateResult<ObjectRef> {
        let bytes = serde_json::to_vec(value).map_err(anyhow::Error::from)?;
        Ok(self
            .store
            .cas
            .seal_object(&bytes, "application/json", namespace, codec_name, 1)
            .map_err(anyhow::Error::from)?
            .object)
    }

    /// The deterministic, read-only view of one subject's activation state.
    pub fn status(&self, agent_id: EntityId) -> UpdateResult<ActivationStatus> {
        let selector = self.store.activation_selector(agent_id)?;
        let history = self.store.activation_records(agent_id)?;
        let open_activation = history
            .iter()
            .rev()
            .find(|record| !record.phase.is_terminal())
            .cloned();
        let live_slot = slots::resolve_live_slot(&self.data_dir)
            .ok()
            .flatten()
            .map(|path| path.to_string_lossy().to_string());
        let generations = list_generations(&self.data_dir)?;
        let launch_receipt = match &selector {
            Some(selector) => self.store.activation_launch_for_selector(agent_id, selector.selector_revision)?,
            None => None,
        };
        Ok(ActivationStatus {
            selector,
            launch_receipt,
            open_activation,
            history,
            live_slot,
            generations,
        })
    }

    /// A deterministic recovery read. It never invents a successor and never
    /// infers the live side from the last error: it reads the selector, the
    /// open activation and the slot directories.
    pub fn recover(&self, agent_id: EntityId) -> UpdateResult<RecoveryReport> {
        let selector = self.store.activation_selector(agent_id)?;
        let open_activation = self.store.open_activation(agent_id)?;
        let mut generations = Vec::new();
        let versions = self.data_dir.join("versions");
        if versions.is_dir() {
            for entry in std::fs::read_dir(&versions)? {
                let entry = entry?;
                if entry.file_type()?.is_dir()
                    && !entry.file_name().to_string_lossy().starts_with(".shenko-stage-")
                {
                    generations.push(entry.file_name().to_string_lossy().to_string());
                }
            }
        }
        let mut missing = Vec::new();
        match (selector.clone(), open_activation.clone()) {
            (Some(selector), Some(record)) => {
                let slot = self.layout().slot_dir(&selector.generation);
                if slot != self.live_slot && !slot.is_dir() {
                    missing.push(format!(
                        "the selector names slot {} which is not on disk",
                        selector.generation.0
                    ));
                }
                if record.phase != ActivationPhase::Activated && record.imported_through.is_none()
                {
                    missing.push(
                        "the open activation has not recorded its imported watermark; run the phase again"
                            .to_string(),
                    );
                }
            }
            (Some(_), None) => {}
            (None, _) => {
                missing.push(
                    "no activation selector; the installation has no committed control authority"
                        .to_string(),
                );
            }
        }
        Ok(RecoveryReport {
            selector,
            open_activation,
            generations,
            missing,
        })
    }

    /// A completed activation may later carry the selected runtime's live
    /// rollback request and resource receipts. Those writes do not reopen the
    /// old handoff or authorize changing any of its selection facts.
    fn verify_completed_observing_activation(
        &self,
        source: &ActivationRecord,
        selected: &ActivationRecord,
        selector: &ActivationSelector,
    ) -> UpdateResult<()> {
        ensure!(source.phase == ActivationPhase::Observing
            && selected.phase == ActivationPhase::Observing,
            "SELECTED_RECOVERY_RECORD_CONFLICT: selected and retired activation facts did not converge");
        if source == selected {
            return Ok(());
        }
        let mut historical = selected.clone();
        historical.record_revision = source.record_revision;
        historical.recovery_closure_ref = source.recovery_closure_ref.clone();
        historical.pending_operations_ref = source.pending_operations_ref.clone();
        historical.inference_allocations_ref = source.inference_allocations_ref.clone();
        ensure!(historical == *source && selected.record_revision > source.record_revision,
            "SELECTED_RECOVERY_RECORD_CONFLICT: completed activation selection facts changed");

        let read_json = |reference: &ObjectRef| -> UpdateResult<serde_json::Value> {
            let bytes = self.store.cas.read_object(&reference.digest).map_err(anyhow::Error::from)?;
            ensure!(Digest::blake3(&bytes) == reference.digest && bytes.len() as u64 == reference.bytes,
                "SELECTED_RECOVERY_RECORD_CONFLICT: live rollback reference integrity mismatch");
            Ok(serde_json::from_slice(&bytes).map_err(anyhow::Error::from)?)
        };
        let original = read_json(&source.recovery_closure_ref)?;
        let mut updated = read_json(&selected.recovery_closure_ref)?;
        let reference: ObjectRef = serde_json::from_value(updated.get("process_handoff_request_ref")
            .cloned().context("completed activation changed without a frozen rollback request")?)
            .map_err(anyhow::Error::from)?;
        let request = read_json(&reference)?;
        let command: crate::cli::UpdateCommand = serde_json::from_value(request.get("command")
            .cloned().context("frozen rollback command missing")?).map_err(anyhow::Error::from)?;
        let frozen: FrozenProcessHandoff = serde_json::from_value(request)
            .map_err(anyhow::Error::from)?;
        ensure!(matches!(command, crate::cli::UpdateCommand::Rollback {
            activation, expected_selector_revision,
        } if activation == selected.activation_id
            && expected_selector_revision == selector.selector_revision)
            && frozen.schema_version == 1 && frozen.agent_id == selector.agent_id
            && frozen.installation_id == self.store.installation_id_for_subject(selector.agent_id)?
            && frozen.source_selector == *selector
            && same_slot_path(&frozen.source_slot, &self.state_slot(&selector.state_ref)?),
            "SELECTED_RECOVERY_RECORD_CONFLICT: frozen request is not this selected activation's rollback");
        let updated = updated.as_object_mut().context("updated recovery closure is not an object")?;
        match original.get("process_handoff_request_ref") {
            Some(previous) => { updated.insert("process_handoff_request_ref".into(), previous.clone()); }
            None => { updated.remove("process_handoff_request_ref"); }
        }
        ensure!(original.as_object() == Some(&*updated),
            "SELECTED_RECOVERY_RECORD_CONFLICT: live rollback changed the original recovery closure");
        if selected.pending_operations_ref != source.pending_operations_ref
            || selected.inference_allocations_ref != source.inference_allocations_ref
        {
            ensure!(selected.pending_operations_ref == selected.inference_allocations_ref,
                "SELECTED_RECOVERY_RECORD_CONFLICT: live rollback resource references disagree");
            let reference = selected.pending_operations_ref.as_ref()
                .context("live rollback removed its resource receipts")?;
            let _: Vec<HandoffParticipantReceipt> = serde_json::from_value(read_json(reference)?)
                .map_err(anyhow::Error::from)?;
        }
        Ok(())
    }

    fn verify_started_selection(
        &self,
        selected: &ActivationSelector,
        mirrored: &ActivationSelector,
    ) -> UpdateResult<()> {
        let same_timeline = selected.selector_revision.checked_sub(mirrored.selector_revision)
            .is_some_and(|delta| delta > 0 && mirrored.active_epoch.checked_add(delta) == Some(selected.active_epoch));
        ensure!(same_timeline,
            "SELECTED_RECOVERY_SELECTOR_CONFLICT: selected controller revision and epoch did not advance together");
        let (head, _) = self.store.load_subject(selected.agent_id)?;
        let binding = self.store.subject_authority_binding(selected.agent_id)?;
        ensure!(head.software_generation == selected.generation
            && head.controller_epoch.0 == selected.active_epoch
            && binding.is_some_and(|binding| binding.software_generation == head.software_generation
                && binding.controller_epoch == head.controller_epoch
                && binding.stamp.subject_id == head.agent_id && binding.stamp.branch_id == head.branch_id),
            "SELECTED_RECOVERY_SELECTOR_CONFLICT: selected controller has no matching authority binding");

        // Launch commits before the controller takes authority and advances
        // the selector. Every successful start leaves this preceding receipt.
        let prior_revision = selected.selector_revision - 1;
        let launch = self.store.activation_launch_for_selector(selected.agent_id, prior_revision)?
            .context("SELECTED_RECOVERY_SELECTOR_CONFLICT: selected controller has no preceding launch receipt")?;
        ensure!(launch["slot_dir"].as_str().is_some_and(|slot| same_slot_path(Path::new(slot), &self.live_slot))
            && launch["selector_revision"].as_u64() == Some(prior_revision)
            && launch["selector_epoch"].as_u64() == Some(selected.active_epoch - 1)
            && launch["generation"].as_str() == Some(selected.generation.0.as_str())
            && ActivationOrigin::deserialize(&launch["origin"]).is_ok_and(|origin| origin == selected.origin)
            && launch["read_only"].as_bool() == Some(false),
            "SELECTED_RECOVERY_SELECTOR_CONFLICT: launch receipt does not bind the selected controller");
        Ok(())
    }

    /// Complete the non-authoritative Activated -> Observing projection after
    /// the selector and launcher pointer have committed. The two independent
    /// ledgers cannot update this phase in one SQLite transaction. Either
    /// write may have been interrupted; the selected generation is determined
    /// by its selector, never by whichever phase happened to be written first.
    ///
    /// No new selection or external work is allowed here. An unfamiliar
    /// revision/record is a conflict, not permission to overwrite history.
    fn converge_observing_activation(
        &self,
        candidate: &Store,
        selector: &ActivationSelector,
        activation_id: EntityId,
        publication: &StorePublication,
        permit: &InstallationPermit,
    ) -> UpdateResult<ActivationRecord> {
        let source_selector = self.store.activation_selector(selector.agent_id)?
            .ok_or(UpdateError::SelectorMissing)?;
        let selected_selector = candidate.activation_selector(selector.agent_id)?
            .ok_or(UpdateError::SelectorMissing)?;
        ensure!(source_selector == *selector && selected_selector == *selector
            && selector.origin == (ActivationOrigin::Activation { activation_id }),
            "OBSERVING_SELECTOR_CONFLICT: both ledgers must agree on the committed activation");
        let mut source = self.store.activation_record(activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        let mut selected = candidate.activation_record(activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        if source.phase == ActivationPhase::Observing && selected.phase == ActivationPhase::Observing {
            self.verify_completed_observing_activation(&source, &selected, selector)?;
            return Ok(selected);
        }
        let mut source_facts = source.clone();
        let mut selected_facts = selected.clone();
        source_facts.phase = ActivationPhase::Activated;
        selected_facts.phase = ActivationPhase::Activated;
        source_facts.record_revision = 0;
        selected_facts.record_revision = 0;
        ensure!(source_facts == selected_facts,
            "OBSERVING_FACT_CONFLICT: the two activation records differ beyond phase/revision");

        let next_source = source.record_revision.checked_add(1)
            .ok_or_else(|| anyhow!("source activation revision exhausted"))?;
        let next_selected = selected.record_revision.checked_add(1)
            .ok_or_else(|| anyhow!("selected activation revision exhausted"))?;
        match (source.phase, selected.phase) {
            (ActivationPhase::Activated, ActivationPhase::Activated) => {
                ensure!(source.record_revision == selected.record_revision,
                    "OBSERVING_REVISION_CONFLICT: equal phases have different revisions");
            }
            (ActivationPhase::Activated, ActivationPhase::Observing) => {
                ensure!(next_source == selected.record_revision,
                    "OBSERVING_REVISION_CONFLICT: selected phase is not the next revision");
            }
            (ActivationPhase::Observing, ActivationPhase::Activated) => {
                ensure!(source.record_revision == next_selected,
                    "OBSERVING_REVISION_CONFLICT: retired phase is not the next revision");
            }
            _ => bail!("OBSERVING_PHASE_CONFLICT: an unexpected activation phase cannot be reconciled"),
        }

        // Write the selected authority first. A crash after either individual
        // update leaves one Observing and one Activated, which this exact
        // comparison can finish after reopening without incrementing twice.
        if selected.phase == ActivationPhase::Activated {
            selected.phase = ActivationPhase::Observing;
            selected = candidate.update_activation_record_under(
                &selected, RecordRevision(selected.record_revision), publication, Some(permit))?;
        }
        if source.phase == ActivationPhase::Activated {
            source.phase = ActivationPhase::Observing;
            source = self.store.update_activation_record_under(
                &source, RecordRevision(source.record_revision), publication, Some(permit))?;
        }
        ensure!(source == selected,
            "OBSERVING_POST_COMMIT_CONFLICT: both ledgers did not converge");
        Ok(selected)
    }

    /// Complete only an already committed candidate selection. Never infer
    /// success/abandonment from the last error or from the launcher pointer.
    /// The caller holds the runtime's control lane or exclusive offline owner.
    pub fn finish_committed_handoff(&self, agent_id: EntityId) -> UpdateResult<()> {
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let permit = InstallationDomain::open(&self.data_dir).map_err(anyhow::Error::from)?
            .acquire().map_err(anyhow::Error::from)?;
        self.finish_committed_handoff_under(agent_id, publication, &permit)
    }

    fn finish_committed_handoff_under(&self, agent_id: EntityId,
        publication: &StorePublication,
        permit: &InstallationPermit) -> UpdateResult<()> {
        // B may still select A->B after C commits B->C. Finish committed
        // successors before following B's historical predecessor: returning
        // through A would hide C and could let reconciliation resume B.
        // Skip historical records whose target selector revision is already
        // strictly behind this ledger's current selector revision before
        // opening any older retired slot's SQLite file read-write.
        let current_revision = self
            .store
            .activation_selector(agent_id)?
            .map(|selector| selector.selector_revision);
        for source_record in self.store.activation_records(agent_id)?.into_iter().rev() {
            if let Some(current_revision) = current_revision
                && source_record.expected_selector_revision.saturating_add(1) < current_revision
            {
                continue;
            }
            let target_slot = self.state_slot(&source_record.to_state_ref)?;
            if target_slot == self.live_slot || !target_slot.join(SLOT_DB_FILENAME).is_file() { continue; }
            let candidate = Store::open_under(target_slot.join(SLOT_DB_FILENAME), publication, Some(permit))?;
            let Some(selected) = candidate.activation_selector(agent_id)? else { continue; };
            if selected.origin != (ActivationOrigin::Activation { activation_id: source_record.activation_id })
                || selected.selector_revision != source_record.expected_selector_revision + 1 { continue; }
            let committed = candidate.activation_record(source_record.activation_id)?
                .ok_or(UpdateError::ActivationNotFound(source_record.activation_id))?;
            ensure!(matches!(committed.phase, ActivationPhase::Activated | ActivationPhase::Observing | ActivationPhase::Retired),
                "candidate selector does not have its atomic activated record");
            let current = self.store.activation_selector(agent_id)?.ok_or(UpdateError::SelectorMissing)?;
            if current.selector_revision > selected.selector_revision { continue; }
            if current.selector_revision == selected.selector_revision {
                ensure!(current == selected, "equal selector revisions disagree; explicit reconciliation required");
            } else {
                ensure!(current.selector_revision == source_record.expected_selector_revision,
                    "retired selector cannot mirror this candidate commit");
                let mut mirror = committed.clone();
                mirror.record_revision = source_record.record_revision;
                self.store.swap_activation_selector_under(current.selector_revision, &selected, &mirror, publication, Some(permit))?;
            }
            let (head, _) = self.store.load_subject(agent_id)?;
            ensure!(head.software_generation == source_record.from_generation,
                "retired head no longer belongs to interrupted activation");
            if head.mode != SubjectMode::Handoff {
                ensure!(head.mode == SubjectMode::Paused, "retired writer is not quiesced; refusing route publication");
                self.store.fence_head_for_handoff_under(&head, head.record_revision, &selected.route_authority_ref, publication, Some(permit))?;
            }
            slots::publish_current_slot_under(&self.data_dir, &target_slot, publication, permit).map_err(anyhow::Error::from)?;
            // Completion also repairs a crash between the two Observing
            // projections. A Retired historical record is not reopened here.
            if matches!(committed.phase, ActivationPhase::Activated | ActivationPhase::Observing) {
                self.converge_observing_activation(&candidate, &selected, source_record.activation_id, publication, permit)?;
            }
            let mirrored = self.store.activation_selector(agent_id)?.ok_or(UpdateError::SelectorMissing)?;
            let committed_selector = candidate.activation_selector(agent_id)?.ok_or(UpdateError::SelectorMissing)?;
            ensure!(mirrored == selected && committed_selector == selected,
                "COMMITTED_RECOVERY_SELECTOR_CONFLICT: completion did not retain the exact selected authority");
            return Ok(());
        }

        // A cold start can instead open selected B while retired A still
        // needs its mirror, fence or phase projection completed. Recovery
        // through A must prove those exact postconditions before admitting B.
        if let Some(selected) = self.store.activation_selector(agent_id)?
            && let ActivationOrigin::Activation { activation_id } = &selected.origin
            && let Some(record) = self.store.activation_record(*activation_id)?
            && selected.generation == record.to_generation
            && matches!(record.phase, ActivationPhase::Activated | ActivationPhase::Observing)
        {
            ensure!(record.agent_id == agent_id && selected.state_ref == record.to_state_ref,
                "SELECTED_RECOVERY_STATE_CONFLICT: selected state differs from committed activation");
            let committed_revision = record.expected_selector_revision.checked_add(1)
                .context("SELECTED_RECOVERY_SELECTOR_CONFLICT: committed selector revision exhausted")?;
            let source_slot = self.state_slot(&record.from_state_ref)?;
            if !same_slot_path(&source_slot, &self.live_slot) {
                let versions = self.data_dir.join("versions");
                ensure!(same_slot_path(&source_slot, &self.data_dir)
                    || source_slot.parent().is_some_and(|parent| same_slot_path(parent, &versions)),
                    "SELECTED_RECOVERY_SOURCE_CONFLICT: retired slot is outside this installation");
                let source_db = source_slot.join(SLOT_DB_FILENAME);
                ensure!(source_db.is_file(),
                    "SELECTED_RECOVERY_SOURCE_MISSING: retired ledger is not available");
                let pointer_published = slots::resolve_live_slot(&self.data_dir)
                    .map_err(anyhow::Error::from)?
                    .is_some_and(|slot| same_slot_path(&slot, &self.live_slot));
                // Verify an already-settled predecessor slot strictly read-only
                // before opening it read-write so normal restarts and live
                // rollbacks never mutate a retired slot's SQLite file bytes.
                if let Ok(retired) =
                    read_retired_postconditions_ro(&source_db, agent_id, *activation_id)
                {
                    let verified = self.verify_retired_postconditions(
                        &selected,
                        &record,
                        committed_revision,
                        retired,
                    );
                    if verified.is_ok()
                        && (pointer_published || selected.selector_revision != committed_revision)
                    {
                        return Ok(());
                    }
                    if selected.selector_revision != committed_revision {
                        return verified;
                    }
                }
                let source = Arc::new(Store::open_under(
                    source_db, publication, Some(permit))?);
                let retired = UpdateService::new(
                    self.data_dir.clone(), source_slot, source,
                    Arc::clone(&self.participants), Arc::clone(&self.builder));
                if selected.selector_revision == committed_revision {
                    retired.finish_committed_handoff_under(agent_id, publication, permit)?;
                }
                let retired_state = RetiredPostconditions {
                    selector: retired.store.activation_selector(agent_id)?,
                    head: Some(retired.store.load_subject(agent_id)?.0),
                    record: retired.store.activation_record(*activation_id)?,
                };
                self.verify_retired_postconditions(
                    &selected,
                    &record,
                    committed_revision,
                    retired_state,
                )?;
                return Ok(());
            }
        }
        Ok(())
    }

    fn verify_retired_postconditions(
        &self,
        selected: &ActivationSelector,
        record: &ActivationRecord,
        committed_revision: u64,
        retired: RetiredPostconditions,
    ) -> UpdateResult<()> {
        let agent_id = record.agent_id;
        let activation_id = record.activation_id;
        let retired_selector = retired.selector.ok_or(UpdateError::SelectorMissing)?;
        let selected_selector = self.store.activation_selector(agent_id)?
            .ok_or(UpdateError::SelectorMissing)?;
        ensure!(selected_selector == *selected
            && retired_selector.agent_id == selected.agent_id
            && retired_selector.origin == selected.origin
            && retired_selector.generation == selected.generation
            && retired_selector.state_ref == selected.state_ref
            && retired_selector.route_authority_ref == selected.route_authority_ref
            && retired_selector.selector_revision == committed_revision
            && retired_selector.active_epoch == record.target_epoch,
            "SELECTED_RECOVERY_SELECTOR_CONFLICT: retired ledger has not mirrored the committed selection");
        let retired_head = retired.head
            .ok_or_else(|| anyhow!("SELECTED_RECOVERY_UNFENCED: retired subject head is missing"))?;
        ensure!(retired_head.mode == SubjectMode::Handoff
            && retired_head.software_generation == record.from_generation
            && retired_head.controller_epoch.0 == retired_selector.active_epoch,
            "SELECTED_RECOVERY_UNFENCED: retired writer still has an admissible head");
        if retired_selector != *selected {
            self.verify_started_selection(selected, &retired_selector)?;
        }
        let retired_record = retired.record
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        let selected_record = self.store.activation_record(activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        self.verify_completed_observing_activation(&retired_record, &selected_record, selected)?;
        Ok(())
    }

    /// Build, copy, migrate and smoke a candidate.
    pub async fn prepare(&self, request: PrepareRequest) -> UpdateResult<ActivationRecord> {
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let authority = self.authority_snapshot()?;
        ensure!(authority.get("primary_claim") == Some(&serde_json::to_value(&request.primary_claim).map_err(anyhow::Error::from)?),
            "request primary claim differs from runtime authority");
        let current = self
            .store
            .activation_selector(request.agent_id)?
            .ok_or(UpdateError::SelectorMissing)?;
        if let Some(open) = self.store.open_activation(request.agent_id)? {
            return Err(UpdateError::ActivationOpen(open.activation_id));
        }
        if request.generation == current.generation {
            bail!(
                "the candidate generation {} is already the current one",
                request.generation.0
            );
        }
        let route_bytes = self.store.cas.read_object(&current.route_authority_ref.digest).map_err(anyhow::Error::from)?;
        let previous_route: RouteAuthority = serde_json::from_slice(&route_bytes).map_err(anyhow::Error::from)?;
        let previous_bytes = std::fs::read(&previous_route.artifact_path)?;
        ensure!(Digest::blake3(&previous_bytes) == previous_route.artifact_digest,
            "previous runnable artifact differs from its committed route");
        let recovery_dir = self.data_dir.join("recovery-programs").join(previous_route.artifact_digest.to_string().replace(':', "-"));
        std::fs::create_dir_all(&recovery_dir)?;
        let permissions = std::fs::metadata(&previous_route.artifact_path)?.permissions();
        let retained_program = slots::retain_file_no_replace(
            &recovery_dir,
            "shenko",
            &previous_bytes,
            Some(permissions),
        ).map_err(anyhow::Error::from)?;
        ensure!(Digest::blake3(&std::fs::read(&retained_program)?) == previous_route.artifact_digest,
            "retained previous executable is incomplete or corrupt");
        {
            let permit = self.store.acquire_installation_permit()?;
            slots::write_slot_manifest_under(&self.live_slot, &slots::SlotManifest {
                schema_version: slots::SlotManifest::SCHEMA_VERSION,
                generation: current.generation.0.clone(), cas_dir: self.cas_dir.to_string_lossy().into_owned(),
                artifact_path: Some(retained_program.to_string_lossy().into_owned()),
                artifact_digest: Some(previous_route.artifact_digest), copied_through_seq: None,
                created_at: chrono::Utc::now().to_rfc3339(),
            }, publication, permit.as_ref()).map_err(anyhow::Error::from)?;
        }

        // The receipt names the original source of this preparation even if
        // the subject advances while the bounded compiler process is running.
        let original_head = self.store.load_subject(request.agent_id)?.0;
        let outcome = match &request.source {
            CandidateSource::Prebuilt { path } => BuildOutcome::prebuilt(path, &request.generation),
            CandidateSource::Build {
                source_dir,
                profile,
                target,
                extra_args,
                timeout_ms,
                probe_timeout_ms,
                jobs,
                target_dir,
            } => {
                let build_request = crate::build::BuildRequest {
                    source_dir: source_dir.clone(),
                    generation: request.generation.clone(),
                    profile: *profile,
                    target: target.clone(),
                    extra_args: extra_args.clone(),
                    binary_name: "shenko".to_string(),
                    timeout_ms: *timeout_ms,
                    probe_timeout_ms: *probe_timeout_ms,
                    jobs: *jobs,
                    target_dir: target_dir.clone(),
                };
                self.builder.build(&build_request).await
            }
        };
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(error) => {
                let receipt = self.seal_build_observation(&request, &current, &authority,
                    &original_head, error.outcome(), Some(error.to_string()));
                let original = UpdateError::Build(error);
                return Err(match receipt {
                    Ok(receipt) => self.retain_prepare_failure(request.agent_id, Some(&receipt), original, publication),
                    Err(error) => self.retain_prepare_failure(request.agent_id, None,
                        UpdateError::BuildEvidence { original: Box::new(original), detail: error.to_string() }, publication),
                });
            }
        };
        let receipt = self.seal_build_observation(&request, &current, &authority,
            &original_head, Some(&outcome), None)
            .map_err(|error| self.retain_prepare_failure(request.agent_id, None, error, publication))?;
        // A completed build is an observation, not a tool-effect settlement.
        // Root it before copying or launching the candidate; cancellation after
        // this boundary cannot make the completed compiler output unreachable.
        let rooted = (|| -> UpdateResult<()> {
            let observed_head = self.store.load_subject(request.agent_id)?.0;
            self.store.append_update_build_observation_under(&observed_head, outcome.build_id, &receipt, publication, None)?;
            Ok(())
        })();
        if let Err(error) = rooted {
            return Err(self.retain_prepare_failure(request.agent_id, Some(&receipt), error, publication));
        }
        let result = self.prepare_built_candidate(&request, &current, &outcome, &receipt, publication).await;
        result.map_err(|error| self.retain_prepare_failure(request.agent_id, Some(&receipt), error, publication))
    }

    fn seal_build_observation(
        &self,
        request: &PrepareRequest,
        current: &ActivationSelector,
        authority: &serde_json::Value,
        original_head: &SubjectBranchHead,
        outcome: Option<&BuildOutcome>,
        failure: Option<String>,
    ) -> UpdateResult<ObjectRef> {
        let outcome_ref = outcome.map(|outcome| outcome.seal(&self.store.cas)).transpose()
            .map_err(UpdateError::Other)?;
        self.seal_json(&serde_json::json!({
            "schema_version": 1, "prepare_request": request,
            "original_selector": current, "original_authority": authority,
            "original_branch_head": original_head, "build_outcome_ref": outcome_ref,
            "provider_error": failure,
            "source_snapshot_frozen": false, "native_operation_settled": false,
        }), "activation", "prepare-build-observation")
    }

    fn retain_prepare_failure(
        &self,
        agent_id: EntityId,
        receipt: Option<&ObjectRef>,
        original: UpdateError,
        publication: &StorePublication,
    ) -> UpdateError {
        // The journal's bounded extra stays small; complete streams and the
        // original request belong to the typed CAS closure, not inline text.
        let receipt = receipt.cloned().map(|mut reference| {
            reference.locator.clear();
            reference
        });
        let context = shenko_store::raw_session::RuntimeErrorContext {
            kind: "update_prepare".into(),
            source_module: module_path!().into(),
            message: original.to_string(),
            extra: serde_json::json!({ "build_receipt_ref": receipt }),
            ..Default::default()
        };
        match self.store.record_runtime_error_under(agent_id, context, publication, None) {
            Ok(_) => original,
            Err(error) => UpdateError::BuildEvidence {
                original: Box::new(original), detail: format!("durable error journal: {error}"),
            },
        }
    }

    async fn prepare_built_candidate(
        &self,
        request: &PrepareRequest,
        current: &ActivationSelector,
        outcome: &BuildOutcome,
        receipt: &ObjectRef,
        publication: &StorePublication,
    ) -> UpdateResult<ActivationRecord> {
        let artifact = outcome.artifact.as_ref().ok_or_else(|| anyhow!("the build produced no artifact"))?;
        ensure!(outcome.exit_code == 0 && artifact.generation == request.generation,
            "the provider outcome does not qualify the requested candidate generation");

        // 2. Copy the live slot into the candidate slot.
        let live = self.live_slot_handle(&current.generation);
        let slot = slots::copy_slot_under(&live, &self.layout(), &request.generation, publication)
            .map_err(anyhow::Error::from)?;
        // Place the candidate program into its slot.
        let artifact_dir = slot.slot_dir.join("artifact");
        std::fs::create_dir_all(&artifact_dir)?;
        let artifact_path = artifact_dir.join("shenko");
        std::fs::copy(&artifact.path, &artifact_path)?;
        ensure!(Digest::blake3(&std::fs::read(&artifact_path)?) == artifact.digest,
            "candidate artifact changed while copied");
        std::fs::File::open(&artifact_path)?.sync_all()?;
        std::fs::File::open(&artifact_dir)?.sync_all()?;
        let slot = AbSlot {
            generation: request.generation.clone(),
            slot_dir: slot.slot_dir.clone(),
            db_path: slot.db_path.clone(),
            cas_dir: self.cas_dir.clone(),
            artifact_path: Some(artifact_path),
            artifact_digest: Some(artifact.digest.clone()),
            is_active: false,
        };
        let mut descriptor = slots::read_slot_manifest(&slot.slot_dir).map_err(anyhow::Error::from)?;
        descriptor.artifact_path = slot.artifact_path.as_ref().map(|path| path.to_string_lossy().into_owned());
        descriptor.artifact_digest = slot.artifact_digest.clone();
        {
            let domain = InstallationDomain::for_store(&slot.db_path, &self.cas_dir).map_err(anyhow::Error::from)?;
            let permit = domain.as_ref().map(|domain| domain.acquire()).transpose().map_err(anyhow::Error::from)?;
            slots::write_slot_manifest_under(&slot.slot_dir, &descriptor, publication, permit.as_ref()).map_err(anyhow::Error::from)?;
        }

        // 3. Migrate the candidate copy by opening it: the store runs its own
        //    schema migration on the copy, never on the live database.
        let candidate_store = {
            let domain = InstallationDomain::for_store(&slot.db_path, &self.cas_dir).map_err(anyhow::Error::from)?;
            let permit = domain.as_ref().map(|domain| domain.acquire()).transpose().map_err(anyhow::Error::from)?;
            Store::open_under(slot.db_path.clone(), publication, permit.as_ref()).map_err(UpdateError::Other)?
        };
        drop(candidate_store);

        // 4. Import the facts committed after the copy.
        let import = migration::import_delta_observed_under(&live.db_path, &slot.db_path, &self.cas_dir, publication)
            .map_err(anyhow::Error::from)?;
        if !import.blocked_units.is_empty() {
            return Err(UpdateError::MigrationBlocked(import.blocked_units));
        }

        // 5. Smoke the candidate against its own copy.
        let artifact_path = slot
            .artifact_path
            .clone()
            .ok_or_else(|| anyhow!("the candidate slot has no artifact"))?;
        let report = smoke::launch_smoke(
            &artifact_path,
            &slot.slot_dir,
            &request.generation,
        )
        .await
        .map_err(|error| UpdateError::SmokeFailed(format!("{error}")))?;

        // 6. Persist the activation record with its sealed references.
        let record = self.build_record(current, request, &live, &slot, &import,
            PreparationEvidence { smoke: &report, build: receipt })?;
        let record = {
            let permit = self.store.acquire_installation_permit()?;
            self.store.create_activation_record_under(&record, publication, permit.as_ref())?
        };
        tracing::info!(
            activation_id = %record.activation_id,
            generation = %request.generation.0,
            imported = ?record.imported_through,
            "activation prepared"
        );
        Ok(record)
    }

    fn build_record(
        &self,
        current: &ActivationSelector,
        request: &PrepareRequest,
        live: &AbSlot,
        slot: &AbSlot,
        import: &ImportReport,
        evidence: PreparationEvidence<'_>,
    ) -> UpdateResult<ActivationRecord> {
        let copied = slots::read_slot_manifest(&slot.slot_dir).map_err(anyhow::Error::from)?;
        let live_watermark = copied.copied_through_seq.map(|seq|
            CommitRef::new(self.store.ledger.ledger_id(), shenko_types::ids::LedgerSeq(seq)));
        let from_state = self.seal_json(
            &serde_json::json!({
                "schema_version": 1,
                "generation": current.generation.0,
                "slot_dir": live.slot_dir.to_string_lossy(),
                "db_path": live.db_path.to_string_lossy(),
                "watermark": live_watermark,
            }),
            "activation",
            "state-copy",
        )?;
        let to_state = self.seal_json(
            &serde_json::json!({
                "schema_version": 1,
                "generation": request.generation.0,
                "slot_dir": slot.slot_dir.to_string_lossy(),
                "db_path": slot.db_path.to_string_lossy(),
                "watermark": import.watermark,
                "copied_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            }),
            "activation",
            "state-copy",
        )?;
        let smoke_evidence = self.seal_json(evidence.smoke, "activation", "smoke-report")?;

        let rollback_plan = self.seal_json(
            &serde_json::json!({
                "schema_version": 1,
                "steps": [
                    "create a new activation record back to the previous generation",
                    "copy the current generation's facts into a fresh state incarnation for the retained program",
                    "swap the selector back with the next epoch",
                    "fence the current generation's head",
                    "publish the retained program route to the fresh state copy"
                ],
                "retains_new_facts": true,
            }),
            "activation",
            "rollback-plan",
        )?;

        let recovery_closure = self.seal_json(
            &serde_json::json!({
                "schema_version": 1,
                "from_slot": live.slot_dir.to_string_lossy(),
                "to_slot": slot.slot_dir.to_string_lossy(),
                "from_artifact": current.route_authority_ref,
                "build_receipt_ref": evidence.build,
                "to_artifact": {
                    "path": slot.artifact_path,
                    "digest": slot.artifact_digest,
                },
                "shared_cas_dir": self.cas_dir.to_string_lossy(),
                "authority": self.authority_snapshot()?,
                "importer": delta_migrator_ref(),
                "object_handles": "content-addressed by digest; the shared CAS is the authority",
            }),
            "activation",
            "recovery-closure",
        )?;

        Ok(ActivationRecord {
            activation_id: EntityId::new(),
            agent_id: request.agent_id,
            from_generation: current.generation.clone(),
            to_generation: request.generation.clone(),
            from_state_ref: from_state,
            to_state_ref: to_state,
            migrator_ref: delta_migrator_ref(),
            recovery_closure_ref: recovery_closure,
            contract_revision: "shenko.update.activation/v1".to_string(),
            phase: ActivationPhase::Smoke,
            w0: live_watermark,
            w1: None,
            imported_through: import.watermark,
            ingress_cursors_ref: None,
            evidence_cursors_ref: None,
            pending_operations_ref: None,
            inference_allocations_ref: None,
            expected_selector_revision: current.selector_revision,
            target_epoch: current.active_epoch + 1,
            smoke_evidence_ref: Some(smoke_evidence),
            rollback_plan_ref: rollback_plan,
            last_error_ref: None,
            record_revision: 0,
            expected_primary_claim: request.primary_claim.clone(),
        })
    }

    /// Quiesce, catch up, swap the selector and fence the retired writer.
    pub async fn activate(
        &self,
        activation_id: EntityId,
        expected_selector_revision: u64,
    ) -> UpdateResult<ActivationOutcome> {
        ensure!(self.participants.inactive_owner_proven,
            "final selection requires the retired runtime's exclusive owner; use process handoff control");
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let result = self.activate_inner(activation_id, expected_selector_revision, publication).await;
        if result.is_err() {
            if let Some(record) = self.store.activation_record(activation_id)? {
                if let Err(cleanup) = self.abort_before_selection(&record, activation_id, expected_selector_revision, &self.layout().slot_dir(&record.to_generation), publication).await {
                    bail!("handoff failed: {}; compensation incomplete: {cleanup}", result.as_ref().unwrap_err());
                }
            }
        }
        result
    }

    async fn activate_inner(&self, activation_id: EntityId, expected_selector_revision: u64,
        publication: &StorePublication) -> UpdateResult<ActivationOutcome> {
        let mut record = self
            .store
            .activation_record(activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        if record.phase != ActivationPhase::Smoke {
            return Err(UpdateError::PhaseMismatch(
                activation_id,
                record.phase,
                ActivationPhase::Smoke,
            ));
        }
        if record.expected_selector_revision != expected_selector_revision {
            bail!(
                "SELECTOR_REVISION_CONFLICT: the activation expects revision {}, the caller asked for {}",
                record.expected_selector_revision,
                expected_selector_revision
            );
        }
        let current = self
            .store
            .activation_selector(record.agent_id)?
            .ok_or(UpdateError::SelectorMissing)?;
        if current.selector_revision != record.expected_selector_revision {
            return Err(UpdateError::PhaseMismatch(
                activation_id,
                record.phase,
                ActivationPhase::Smoke,
            ));
        }

        // 0b. The sealed smoke evidence must actually say the candidate
        //     passed, and it must name this activation's target generation.
        //     A failed, absent or foreign report refuses the swap before
        //     anything is quiesced: the working runtime is never replaced
        //     by a candidate its own smoke rejected (docs/specs/self-update.md:
        //     "a missing/malformed manifest, failed command or failed report
        //     is an error").
        self.verify_smoke_evidence(&record, publication)?;

        // 0c. The program that would become the selection must still be the
        //     one its smoke ran against. Refusing here — before any resource
        //     is quiesced — keeps the working runtime untouched.
        self.verified_candidate_program(&record)?;

        // 1. The subject pauses at a boundary; a running primary is fenced
        //    here, a stopped one has already stopped admitting decisions.
        let quiesce_request = self.quiesce_subject(record.agent_id, activation_id, publication).await?;

        // 2. Every participant releases its generation-bound resources.
        let participant_receipts = self
            .participants
            .quiesce_all()
            .await
            .map_err(|error| self.fail_open(record.clone(), format!("{error}"), publication))?;
        if !participant_receipts.is_empty() || record.pending_operations_ref.is_none() {
            record.pending_operations_ref = Some(self.seal_json(&participant_receipts, "activation", "resource-handoff-receipts")?);
            record.inference_allocations_ref = record.pending_operations_ref.clone();
        }
        record.phase = ActivationPhase::Handoff;
        record = self.store.update_activation_record_under(&record, RecordRevision(record.record_revision), publication, None)?;

        // 3b. The claim this hand-over was prepared under must still be the
        //     committed one; a changed claim refuses the swap.
        self.check_primary_claim(&record, quiesce_request).await?;

        // The final snapshot, authority recheck, selector/head and route
        // publication share one physical reservation. All async teardown and
        // preparation happened before it; no writer may slip into the gap.
        let permit = InstallationDomain::open(&self.data_dir).map_err(anyhow::Error::from)?
            .acquire().map_err(anyhow::Error::from)?;
        self.check_primary_claim_under(&record, &permit)?;

        // 3. The final import up to the live watermark.
        let slot = self
            .layout()
            .slot_dir(&record.to_generation)
            .join(SLOT_DB_FILENAME);
        let import = migration::import_delta_under(&self.live_slot.join(SLOT_DB_FILENAME), &slot, &self.cas_dir, publication, Some(&permit))
            .map_err(anyhow::Error::from)?;
        if !import.blocked_units.is_empty() {
            drop(permit);
            return Err(self.fail_open(record, format!("{:?}", import.blocked_units), publication));
        }
        let w1 = import
            .watermark
            .ok_or_else(|| anyhow!("the live watermark could not be read"))?;
        self.check_primary_claim_under(&record, &permit)?;

        // 4. The selector swap in the candidate copy — the linearization
        //    point. Before this commit the candidate has no authority.
        let candidate_store =
            Store::open_under(slot.parent().unwrap().join(SLOT_DB_FILENAME), publication, Some(&permit))
                .map_err(UpdateError::Other)?;
        let mut candidate_record = self
            .store
            .activation_record(record.activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        candidate_record.w1 = Some(w1);
        candidate_record.imported_through = Some(w1);
        let next = ActivationSelector {
            agent_id: record.agent_id,
            selector_revision: current.selector_revision + 1,
            active_epoch: record.target_epoch,
            generation: record.to_generation.clone(),
            state_ref: record.to_state_ref.clone(),
            origin: ActivationOrigin::Activation {
                activation_id: record.activation_id,
            },
            route_authority_ref: record.to_state_ref.clone(),
        };
        // The program verified before quiescing is the one this CAS selects.
        // Re-reading it here refuses a swap that happened in between instead
        // of committing authority to bytes nobody smoked.
        let (executable, artifact_digest) = self.verified_candidate_program(&record)?;
        let executable = executable.to_string_lossy().into_owned();
        let route = RouteAuthority {
            schema_version: RouteAuthority::SCHEMA_VERSION,
            agent_id: record.agent_id,
            generation: record.to_generation.clone(),
            active_epoch: next.active_epoch,
            selector_revision: next.selector_revision,
            data_dir: self.data_dir.to_string_lossy().to_string(),
            slot_dir: slot.parent().unwrap().to_string_lossy().to_string(),
            artifact_path: executable.clone(),
            artifact_digest,
            launch_command: vec![
                executable,
                "--data-dir".to_string(),
                self.data_dir.to_string_lossy().to_string(),
                "start".to_string(),
            ],
            primary_claim: record.expected_primary_claim.clone(),
            activation_id: Some(record.activation_id),
        };
        // The route authority is a content-addressed fact of the shared CAS.
        let route_bytes = serde_json::to_vec(&route).map_err(anyhow::Error::from)?;
        let route_ref = candidate_store
            .cas
            .seal_object(&route_bytes, "application/json", "activation", "route-authority", 1)
            .map_err(anyhow::Error::from)?
            .object;
        let next = ActivationSelector {
            route_authority_ref: route_ref,
            ..next
        };
        let (swapped_selector, _, commit) = candidate_store
            .activate_successor_under(expected_selector_revision, &next, &candidate_record, publication, Some(&permit))
            .map_err(UpdateError::CandidateStore)?;
        drop(candidate_store);

        // 5. The retired copy mirrors the swap and its writer is fenced.
        //    Its steps are bound to the old epoch, so it can no longer admit
        //    a decision even while its files are still readable.
        let (head, head_revision) = {
            let (head, _) = self
                .store
                .load_subject(record.agent_id)
                .map_err(UpdateError::CandidateStore)?;
            (head.clone(), head.record_revision)
        };
        if head.software_generation != record.from_generation {
            bail!(
                "the live head's generation {} does not match the activation's from-generation {}",
                head.software_generation.0,
                record.from_generation.0
            );
        }
        let reason = self.seal_json(
            &serde_json::json!({
                "activation_id": record.activation_id,
                "new_epoch": swapped_selector.active_epoch,
                "new_generation": swapped_selector.generation.0,
                "new_slot": route.slot_dir,
            }),
            "activation",
            "handoff-reason",
        )?;
        let (_, mirrored_record, _) = self
            .store
            .swap_activation_selector_under(expected_selector_revision, &swapped_selector, &candidate_record, publication, Some(&permit))
            .map_err(UpdateError::CandidateStore)?;
        let fenced = self
            .store
            .fence_head_for_handoff_under(&head, head_revision, &reason, publication, Some(&permit))
            .map_err(UpdateError::CandidateStore)?;
        let _ = mirrored_record;

        // 6. The route publication: the launcher pointer. It follows the
        //    swap; it never creates authority.
        slots::publish_current_slot_under(&self.data_dir, slot.parent().unwrap(), publication, &permit)
            .map_err(anyhow::Error::from)?;

        // A crash between the two non-atomic phase writes is recoverable
        // from the selected authority and the original activation identity.
        // Never report Observing if the ledger pair does not agree.
        let selected_store = Store::open_under(slot.clone(), publication, Some(&permit))?;
        let observed = self.converge_observing_activation(
            &selected_store, &swapped_selector, activation_id, publication, &permit)?;

        tracing::info!(
            activation_id = %record.activation_id,
            commit = %commit,
            generation = %swapped_selector.generation.0,
            "activation swapped"
        );
        Ok(ActivationOutcome {
            record: observed,
            selector: swapped_selector,
            commit,
            fenced_head: fenced,
            participants: participant_receipts,
        })
    }

    /// Roll the control authority back to the previous generation.
    ///
    /// This is a new activation, not a phase. The current generation's new
    /// facts are copied into a fresh state incarnation first; then the selector
    /// swaps back with the next epoch.
    pub async fn rollback(
        &self,
        activation_id: EntityId,
        expected_selector_revision: u64,
    ) -> UpdateResult<ActivationOutcome> {
        ensure!(self.participants.inactive_owner_proven,
            "final rollback requires the retired runtime's exclusive owner; use process handoff control");
        let publication_owner = StorePublication::acquire(self.cas_dir.clone())?;
        let publication = &publication_owner;
        publication.validate_cas(self.store.cas.base())?;
        let request_id = EntityId::new();
        let result = self.rollback_inner(activation_id, expected_selector_revision, request_id, publication).await;
        if result.is_err() {
            if let Some(record) = self.store.activation_record(activation_id)? {
                let target = self.layout().rollback_slot_dir(&record.from_generation, request_id);
                // Preserve the primary failure before any recovery/compensation
                // can fail independently and obscure the actual refusal.
                let original = result.as_ref().unwrap_err();
                let context = shenko_store::raw_session::RuntimeErrorContext {
                    kind: "update_rollback".into(), source_module: module_path!().into(),
                    message: format!("{original:#}"),
                    extra: serde_json::json!({"activation_id": activation_id,
                        "request_id": request_id, "candidate_slot": target}),
                    ..Default::default()
                };
                let evidence_error = self.store.record_runtime_error_under(
                    record.agent_id, context, publication, None).err();
                let cleanup_error = self.abort_before_selection(
                    &record, request_id, expected_selector_revision, &target, publication).await.err();
                if evidence_error.is_some() || cleanup_error.is_some() {
                    bail!("rollback failed: {original:#}; primary error evidence={evidence_error:?}; compensation={cleanup_error:?}");
                }
            }
        }
        result
    }

    async fn rollback_inner(&self, activation_id: EntityId, expected_selector_revision: u64, request_id: EntityId,
        publication: &StorePublication) -> UpdateResult<ActivationOutcome> {
        let rollback_authority = self.authority_snapshot()?;
        let record = self
            .store
            .activation_record(activation_id)?
            .ok_or(UpdateError::ActivationNotFound(activation_id))?;
        if record.phase == ActivationPhase::Retired || record.phase == ActivationPhase::Abandoned {
            return Err(UpdateError::PhaseMismatch(
                activation_id,
                record.phase,
                ActivationPhase::Activated,
            ));
        }
        let current = self
            .store
            .activation_selector(record.agent_id)?
            .ok_or(UpdateError::SelectorMissing)?;
        if current.selector_revision != expected_selector_revision {
            bail!(
                "SELECTOR_REVISION_CONFLICT: the selector is at revision {}, the caller asked for {}",
                current.selector_revision,
                expected_selector_revision
            );
        }
        ensure!(current.generation == record.to_generation, "rollback source is not the currently selected generation");
        let from_slot = self.live_slot.join(SLOT_DB_FILENAME);
        let previous_slot = self.state_slot(&record.from_state_ref)?;
        // Verify the retained rollback closure and binary BEFORE quiescing the
        // live generation so tampering or missing custody never stops the
        // working runtime.
        let (retained_executable, retained_digest, retained_recovery) =
            self.verified_rollback_program(&record, &previous_slot)?;

        // 1. Fence the newer writer: it must not produce more facts while we
        //    take its state.
        let _quiesce_request = self.quiesce_subject(record.agent_id, request_id, publication).await?;
        let participants = self
            .participants
            .quiesce_all()
            .await
            .map_err(UpdateError::Other)?;

        // 2. Use the declared typed recovery/conflict units. Never overwrite
        // a conflicting task/effect closure as a generic row merge.
        // Bring the fresh current-state copy through the retained program's smoke. The final snapshot is
        // taken again under the cutover permit after that subprocess exits.
        // Never graft B's current facts onto retired A: its planned rows and
        // exact historical selector/head are still evidence for A -> B recovery.
        // A fresh, re-keyed consistent B copy has those facts already and grants
        // no authority until this rollback's own selector CAS commits.
        let candidate = slots::copy_rollback_slot_under(
            &self.live_slot_handle(&current.generation), &self.layout(),
            &record.from_generation, request_id, publication).map_err(anyhow::Error::from)?;
        let to_slot = candidate.db_path.clone();
        let artifact_dir = candidate.slot_dir.join("artifact");
        std::fs::create_dir(&artifact_dir)?;
        let candidate_executable = artifact_dir.join("shenko");
        let program_bytes = std::fs::read(&retained_executable)?;
        ensure!(Digest::blake3(&program_bytes) == retained_digest,
            "retained rollback program changed while copied");
        let mut program_file = std::fs::OpenOptions::new().create_new(true)
            .write(true).open(&candidate_executable)?;
        program_file.set_permissions(std::fs::metadata(&retained_executable)?.permissions())?;
        std::io::Write::write_all(&mut program_file, &program_bytes)?;
        program_file.sync_all()?;
        drop(program_file);
        drop(program_bytes);
        std::fs::File::open(&artifact_dir)?.sync_all()?;
        let mut descriptor = slots::read_slot_manifest(&candidate.slot_dir).map_err(anyhow::Error::from)?;
        descriptor.artifact_path = Some(candidate_executable.to_string_lossy().into_owned());
        descriptor.artifact_digest = Some(retained_digest.clone());
        {
            let permit = self.store.acquire_installation_permit()?;
            slots::write_slot_manifest_under(&candidate.slot_dir, &descriptor,
                publication, permit.as_ref()).map_err(anyhow::Error::from)?;
        }
        let initial_import = migration::import_rollback_delta_under(&from_slot, &to_slot, &self.cas_dir, publication, None)
            .map_err(anyhow::Error::from)?;
        if !initial_import.blocked_units.is_empty() {
            return Err(UpdateError::MigrationBlocked(initial_import.blocked_units));
        }
        ensure!(self.authority_snapshot()? == rollback_authority,
            "rollback authority changed during catchup");
        let mut recovery = serde_json::json!({
            "schema_version": 1, "authority": rollback_authority,
            "rollback_of": record.activation_id,
            "retained_program_closure_ref": record.recovery_closure_ref,
            "retained_program_state_ref": record.from_state_ref,
            "from_slot": self.live_slot, "to_slot": candidate.slot_dir,
            "from_artifact": current.route_authority_ref,
            "to_artifact": {"path": candidate_executable, "digest": retained_digest},
            "shared_cas_dir": self.cas_dir, "importer": delta_migrator_ref(),
        });
        // Retain the exact frozen live-helper request from the integrity-checked
        // source closure. Offline rollback does not synthesize a request.
        if let Some(request_ref) = retained_recovery.get("process_handoff_request_ref") {
            recovery["process_handoff_request_ref"] = request_ref.clone();
        }
        let rollback_recovery = self.seal_json(&recovery, "activation", "recovery-closure")?;
        let rollback_state = self.seal_json(&serde_json::json!({
            "schema_version": 1, "generation": record.from_generation,
            "slot_dir": candidate.slot_dir, "db_path": candidate.db_path,
            "watermark": initial_import.watermark,
            "source_state_ref": current.state_ref,
            "source_ledger_id": self.store.ledger.ledger_id(),
        }), "activation", "state-copy")?;

        // 3. Smoke the verified retained executable against the new state copy
        //    exactly like a forward candidate: a failed or absent report is an
        //    error and no rollback record is created for it. The working
        //    runtime stays selected and its quiesced writers are resumed.
        let rollback_smoke = smoke::launch_smoke(
            &candidate_executable,
            &candidate.slot_dir,
            &record.from_generation,
        ).await.map_err(|error| UpdateError::SmokeFailed(error.to_string()))?;

        let permit = InstallationDomain::open(&self.data_dir).map_err(anyhow::Error::from)?
            .acquire().map_err(anyhow::Error::from)?;
        let reserved_authority = self.authority_snapshot_under(&permit)?;
        ensure!(reserved_authority == rollback_authority,
            "rollback authority changed before final selection");
        // Re-verify the retained executable bytes and sealed custody under the
        // cutover permit immediately before committing the rollback selector.
        let (_, verified_digest, _) = self.verified_rollback_program(&record, &previous_slot)?;
        ensure!(verified_digest == retained_digest
            && slots::read_slot_manifest(&candidate.slot_dir).map_err(anyhow::Error::from)? == descriptor
            && Digest::blake3(&std::fs::read(&candidate_executable)?) == verified_digest,
            "rollback candidate changed after its bounded smoke");
        let import = migration::import_rollback_delta_under(&from_slot, &to_slot, &self.cas_dir, publication, Some(&permit))
            .map_err(anyhow::Error::from)?;
        if !import.blocked_units.is_empty() {
            return Err(UpdateError::MigrationBlocked(import.blocked_units));
        }
        let rollback_record = ActivationRecord {
            activation_id: EntityId::new(),
            agent_id: record.agent_id,
            from_generation: current.generation.clone(),
            to_generation: record.from_generation.clone(),
            from_state_ref: current.state_ref.clone(),
            to_state_ref: rollback_state,
            migrator_ref: delta_migrator_ref(),
            recovery_closure_ref: rollback_recovery,
            contract_revision: record.contract_revision.clone(),
            phase: ActivationPhase::Handoff,
            // The forward activation's watermark is not where this rollback
            // starts: the live generation kept committing after it.
            w0: import.source_watermark_before.or(record.w1),
            w1: import.watermark,
            imported_through: import.watermark,
            ingress_cursors_ref: record.ingress_cursors_ref.clone(),
            evidence_cursors_ref: record.evidence_cursors_ref.clone(),
            pending_operations_ref: record.pending_operations_ref.clone(),
            inference_allocations_ref: record.inference_allocations_ref.clone(),
            expected_selector_revision: current.selector_revision,
            target_epoch: current.active_epoch + 1,
            smoke_evidence_ref: Some(self.seal_json(&rollback_smoke, "activation", "rollback-smoke")?),
            rollback_plan_ref: record.rollback_plan_ref.clone(),
            last_error_ref: None,
            record_revision: 0,
            expected_primary_claim: serde_json::from_value(reserved_authority["primary_claim"].clone())
                .map_err(anyhow::Error::from)?,
        };
        let rollback_record = self.store.create_activation_record_under(&rollback_record, publication, Some(&permit))?;

        // 4. Grant authority to the fresh state copy running the older program.
        let old_store = Store::open_under(
            candidate.db_path.clone(),
            publication,
            Some(&permit),
        )
        .map_err(UpdateError::Other)?;
        let verified_executable_str = candidate_executable.to_string_lossy().into_owned();
        let rollback_route = RouteAuthority {
            schema_version: RouteAuthority::SCHEMA_VERSION,
            agent_id: record.agent_id, generation: record.from_generation.clone(),
            active_epoch: rollback_record.target_epoch, selector_revision: current.selector_revision + 1,
            data_dir: self.data_dir.to_string_lossy().into_owned(),
            slot_dir: candidate.slot_dir.to_string_lossy().into_owned(),
            artifact_path: verified_executable_str.clone(),
            artifact_digest: verified_digest,
            launch_command: vec![verified_executable_str, "--data-dir".into(),
                self.data_dir.to_string_lossy().into_owned(), "start".into()],
            primary_claim: rollback_record.expected_primary_claim.clone(),
            activation_id: Some(rollback_record.activation_id),
        };
        let rollback_route_ref = self.seal_json(&rollback_route, "activation", "route-authority")?;
        old_store.create_activation_record_under(&rollback_record, publication, Some(&permit))?;
        let next = ActivationSelector {
            agent_id: record.agent_id,
            selector_revision: current.selector_revision + 1,
            active_epoch: rollback_record.target_epoch,
            generation: record.from_generation.clone(),
            state_ref: rollback_record.to_state_ref.clone(),
            origin: ActivationOrigin::Activation {
                activation_id: rollback_record.activation_id,
            },
            route_authority_ref: rollback_route_ref,
        };
        let successor = old_store
            .activate_successor_under(current.selector_revision, &next, &rollback_record, publication, Some(&permit));
        // This commit is the one that renames the head to the rollback's
        // generation and resumes the quiesce it just took. When it fails, the
        // caller still answers "awaiting_old_process_retirement", so the only
        // surviving explanation is this record. A committed selector with no
        // successor and no reason is otherwise indistinguishable from a crash.
        if let Err(error) = &successor {
            self.record_rollback_step(&record, &rollback_record, &next, "activate_successor", error);
        }
        let (swapped, _, commit) = successor.map_err(UpdateError::CandidateStore)?;

        // 5. The newer copy mirrors the swap back and is fenced.
        let (head, head_revision) = {
            let (head, _) = self
                .store
                .load_subject(record.agent_id)
                .map_err(UpdateError::CandidateStore)?;
            (head.clone(), head.record_revision)
        };
        let reason = self.seal_json(
            &serde_json::json!({
                "activation_id": rollback_record.activation_id,
                "rollback_of": record.activation_id,
                "new_epoch": swapped.active_epoch,
                "new_generation": swapped.generation.0,
            }),
            "activation",
            "handoff-reason",
        )?;
        self.store
            .swap_activation_selector_under(current.selector_revision, &swapped, &rollback_record, publication, Some(&permit))
            .map_err(UpdateError::CandidateStore)?;
        let fenced = self
            .store
            .fence_head_for_handoff_under(&head, head_revision, &reason, publication, Some(&permit))
            .map_err(UpdateError::CandidateStore)?;

        // 6. Publish the new state slot running the retained program.
        slots::publish_current_slot_under(&self.data_dir, &candidate.slot_dir, publication, &permit)
            .map_err(anyhow::Error::from)?;

        // 7. Converge the same Activated -> Observing projection as a forward
        // activation. Either interrupted phase write can be completed from
        // the committed selector without changing the rollback's bindings.
        let rollback_record = self.converge_observing_activation(
            &old_store, &swapped, rollback_record.activation_id, publication, &permit)?;

        tracing::info!(
            activation_id = %rollback_record.activation_id,
            commit = %commit,
            generation = %swapped.generation.0,
            "activation rolled back"
        );
        Ok(ActivationOutcome {
            record: rollback_record,
            selector: swapped,
            commit,
            fenced_head: fenced,
            participants,
        })
    }

    /// Record a failure on an activation and stop it, without destroying its
    /// history. The returned error carries what happened.
    fn fail_open(&self, record: ActivationRecord, detail: String, publication: &StorePublication) -> UpdateError {
        let mut failed = record;
        failed.phase = ActivationPhase::Abandoned;
        match self.seal_json(&serde_json::json!({"error": &detail, "observed_at": chrono::Utc::now()}),
            "activation", "activation-failure") {
            Ok(reference) => failed.last_error_ref = Some(reference),
            Err(error) => return UpdateError::Other(anyhow!("activation failed: {detail}; failure evidence could not be sealed: {error}")),
        }
        if let Err(error) = self.store.update_activation_record_under(
            &failed,
            RecordRevision(failed.record_revision), publication, None) {
            return UpdateError::Other(anyhow!("activation failed: {detail}; failure state could not be committed: {error}"));
        }
        UpdateError::Other(anyhow::anyhow!("activation abandoned: {detail}"))
    }

    /// Re-read the sealed smoke evidence of a Smoke-phase activation and
    /// refuse the swap when it is missing, reports a failure, or names a
    /// generation other than this record's target. The refusal abandons the
    /// activation with the outcome named in `last_error_ref`; integrity or
    /// decoding failures stay loud errors instead.
    fn verify_smoke_evidence(&self, record: &ActivationRecord, publication: &StorePublication) -> UpdateResult<()> {
        let evidence = match record.smoke_evidence_ref.as_ref() {
            Some(evidence) => evidence,
            None => {
                return Err(self.refuse_smoke(
                    record,
                    "the activation has no saved smoke report; a missing report is not a pass", publication));
            }
        };
        let bytes = self
            .store
            .cas
            .read_object(&evidence.digest)
            .map_err(anyhow::Error::from)?;
        ensure!(
            Digest::blake3(&bytes) == evidence.digest && bytes.len() as u64 == evidence.bytes,
            "smoke evidence reference integrity mismatch"
        );
        let report: SmokeReport = serde_json::from_slice(&bytes).map_err(anyhow::Error::from)?;
        if !report.passed {
            return Err(self.refuse_smoke(
                record,
                &format!("the saved smoke report did not pass: {}", smoke::describe_failure(&report)), publication));
        }
        if report.generation != record.to_generation.0 {
            return Err(self.refuse_smoke(
                record,
                &format!(
                    "the saved smoke report names generation {}, not this activation's target {}",
                    report.generation, record.to_generation.0
                ), publication));
        }
        Ok(())
    }

    /// Abandon an activation whose smoke evidence does not qualify it, then
    /// return the refusal. The saved failure becomes the record's
    /// `last_error_ref`, so the decision stays inspectable afterwards.
    fn refuse_smoke(&self, record: &ActivationRecord, detail: &str, publication: &StorePublication) -> UpdateError {
        let _ = self.fail_open(record.clone(), detail.to_string(), publication);
        UpdateError::SmokeFailed(detail.to_string())
    }

    fn state_slot(&self, state_ref: &ObjectRef) -> UpdateResult<PathBuf> {
        let bytes = self.store.cas.read_object(&state_ref.digest).map_err(anyhow::Error::from)?;
        ensure!(Digest::blake3(&bytes) == state_ref.digest && bytes.len() as u64 == state_ref.bytes,
            "state-copy reference integrity mismatch");
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(anyhow::Error::from)?;
        Ok(PathBuf::from(value.get("slot_dir").and_then(|value| value.as_str())
            .context("retained state copy has no slot directory")?))
    }

    async fn abort_before_selection(&self, record: &ActivationRecord, request_id: EntityId,
        expected: u64, target_slot: &Path, publication: &StorePublication) -> UpdateResult<()> {
        publication.validate_cas(self.store.cas.base())?;
        let Some(request) = self.store.subject_quiesce(request_id)? else { return Ok(()); };
        let permit = InstallationDomain::open(&self.data_dir).map_err(anyhow::Error::from)?
            .acquire().map_err(anyhow::Error::from)?;
        let target_db = target_slot.join(SLOT_DB_FILENAME);
        let selected = match std::fs::metadata(&target_db) {
            Ok(metadata) => {
                ensure!(metadata.is_file(), "handoff target database is not a regular file");
                let conn = rusqlite::Connection::open_with_flags(&target_db,
                    rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(anyhow::Error::from)?;
                shenko_store::activation::read_selector(&conn, record.agent_id)?
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
                && target_slot == self.layout().rollback_slot_dir(&record.from_generation, request_id) => {
                // This fresh rollback copy may fail before publication. Once
                // any record names it, absence is no longer proof of no CAS.
                for known in self.store.activation_records(record.agent_id)? {
                    ensure!(self.state_slot(&known.to_state_ref)? != target_slot,
                        "rollback candidate disappeared after its activation record was created");
                }
                None
            }
            Err(error) => return Err(error.into()),
        };
        if selected.as_ref().is_some_and(|selector| selector.selector_revision > expected) {
            // The CAS already committed: old admissions MUST stay closed.
            // Deterministic completion reconciles mirror/fence/pointer.
            return Ok(());
        }
        let current = self.store.activation_selector(record.agent_id)?.ok_or(UpdateError::SelectorMissing)?;
        ensure!(current.selector_revision == expected && current.generation == request.generation,
            "aborted handoff no longer owns the source selection");
        let pending = self.store.activation_records(record.agent_id)?.into_iter()
            .filter(|record| record.phase == ActivationPhase::Handoff
                && record.expected_selector_revision == expected && record.from_generation == request.generation)
            .collect::<Vec<_>>();
        ensure!(pending.len() <= 1, "multiple pending handoffs bind the same selection");
        if let Some(pending) = pending.first() {
            self.abandon_interrupted_handoff(pending, &request, publication, &permit)?;
        }
        let subject = self.store.resume_subject_quiesce_under(record.agent_id, request_id, publication, Some(&permit));
        drop(permit);
        let resources = self.participants.resume_all().await;
        match (resources, subject) {
            (Ok(()), Ok(_)) => Ok(()),
            (resources, subject) => bail!("resource resume={resources:?}; subject resume={subject:?}"),
        }
    }

    /// Ask the running subject to pause at a boundary and wait for the
    /// durable `Paused` state. Returns the quiesce request id (nil when the
    /// subject was already paused) so an abandoned hand-over can resume it.
    async fn quiesce_subject(&self, agent_id: EntityId, request_id: EntityId, publication: &StorePublication) -> UpdateResult<EntityId> {
        let (head, _) = self.store.load_subject(agent_id).map_err(UpdateError::CandidateStore)?;
        if head.mode == SubjectMode::Paused {
            return Ok(EntityId::nil());
        }
        if head.mode != SubjectMode::Active {
            bail!(
                "the subject's mode is {:?}; the hand-over needs an active or paused subject",
                head.mode
            );
        }
        self.store
            .request_subject_quiesce_under(agent_id, request_id, publication, None)
            .map_err(UpdateError::CandidateStore)?;
        if self.participants.inactive_owner_proven
            || !self.participants.subject_driver_running.load(std::sync::atomic::Ordering::Acquire) {
            self.store.pause_subject_at_boundary_under(&head, publication, None)?;
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            match self.store.subject_quiesce(request_id).map_err(UpdateError::CandidateStore)? {
                Some(record)
                    if record.state
                        == shenko_store::runtime_boundary::SubjectQuiesceState::Paused =>
                {
                    return Ok(request_id);
                }
                Some(_) => {}
                None => {
                    return Err(UpdateError::SubjectNotPaused);
                }
            }
            if std::time::Instant::now() > deadline {
                return Err(UpdateError::SubjectNotPaused);
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }
}

struct RetiredPostconditions {
    selector: Option<ActivationSelector>,
    head: Option<SubjectBranchHead>,
    record: Option<ActivationRecord>,
}

/// Read the retired predecessor's mirrored selector, fenced branch head, and
/// activation record in one read-only SQLite snapshot without opening the
/// retired database read-write.
fn read_retired_postconditions_ro(
    db_path: &Path,
    agent_id: EntityId,
    activation_id: EntityId,
) -> UpdateResult<RetiredPostconditions> {
    let mut conn = rusqlite::Connection::open_with_flags(
        db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(anyhow::Error::from)?;
    conn.execute_batch("PRAGMA query_only=ON; PRAGMA busy_timeout=5000;")
        .map_err(anyhow::Error::from)?;
    let tx = conn.transaction().map_err(anyhow::Error::from)?;
    let selector = shenko_store::activation::read_selector(&tx, agent_id)?;
    let record = shenko_store::activation::read_activation_record(&tx, activation_id)?;
    let head_row: Option<(String, i64, String)> = tx
        .query_row(
            "SELECT data, record_revision, next_step_id FROM subject_branch_heads WHERE agent_id=?1",
            [agent_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(anyhow::Error::from)?;
    let head = match head_row {
        Some((json, revision, next_step_id)) => {
            let head: SubjectBranchHead =
                serde_json::from_str(&json).map_err(anyhow::Error::from)?;
            ensure!(
                head.agent_id == agent_id
                    && u64::try_from(revision).ok() == Some(head.record_revision.0)
                    && next_step_id == head.next_step_id.to_string(),
                "retired branch head metadata mismatch"
            );
            let step_json: Option<String> = tx
                .query_row(
                    "SELECT data FROM subject_steps WHERE step_id=?1 AND branch_id=?2",
                    rusqlite::params![head.next_step_id.to_string(), head.branch_id.0.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(anyhow::Error::from)?;
            let step: SubjectStep = serde_json::from_str(
                &step_json.context("retired branch head next_step_id has no stored step")?,
            )
            .map_err(anyhow::Error::from)?;
            ensure!(
                step.step_id == head.next_step_id
                    && step.branch_id == head.branch_id
                    && step.step_no == head.committed_step_no + 1
                    && step.expected_parent_commit == head.committed_at
                    && step.controller_epoch == head.controller_epoch
                    && step.software_generation == head.software_generation,
                "retired branch head step binding mismatch"
            );
            Some(head)
        }
        None => None,
    };
    tx.commit().map_err(anyhow::Error::from)?;
    Ok(RetiredPostconditions {
        selector,
        head,
        record,
    })
}

/// Whether two slot paths name the same directory. Canonicalization tolerates
/// symlinked data directories; an unreadable path is compared as written.
fn same_slot_path(left: &Path, right: &Path) -> bool {
    let canonical = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    canonical(left) == canonical(right)
}

/// The generation directories of an installation, oldest first.
fn list_generations(data_dir: &Path) -> UpdateResult<Vec<String>> {
    let mut generations = Vec::new();
    let versions = data_dir.join("versions");
    if versions.is_dir() {
        for entry in std::fs::read_dir(&versions)? {
            let entry = entry?;
            if entry.file_type()?.is_dir()
                && !entry.file_name().to_string_lossy().starts_with(".shenko-stage-")
            {
                generations.push(entry.file_name().to_string_lossy().to_string());
            }
        }
    }
    generations.sort();
    Ok(generations)
}

/// The identity of the same-schema delta importer.
pub fn delta_migrator_ref() -> VersionRef {
    const DELTA_MIGRATOR: &[u8] =
        b"shenko.update.delta_import/v1: compare rows by key, write the differing ones, copy the commits they reference; blocked units are reported with a name, never silently migrated";
    let digest = Digest::blake3(DELTA_MIGRATOR);
    VersionRef {
        artifact: ArtifactRef {
            digest: digest.clone(),
            locator: "builtin:update-delta-import-v1".to_string(),
        },
        symbol: "shenko.update.delta_import".to_string(),
        schema: SchemaRef {
            name: "update-delta-import/v1".to_string(),
            major: 1,
            digest: digest.clone(),
        },
    }
}

#[cfg(test)]
#[path = "handoff_tests.rs"]
mod handoff_tests;
