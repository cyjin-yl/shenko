//! Node-backed runtime authority at the Store's actual admission boundary.
//!
//! Consensus runs before either database is reserved. The final Node RESERVED
//! lock is held across the Store transaction; a quorum grant binds one exact
//! action, while an availability branch has only its explicit local authority.
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use parking_lot::Mutex;
use shenko_node::{ControlAdmissionError, ControlEntry, Node, NodeAuthorityGuard};
use shenko_store::{Store, timing::measure};
use shenko_types::{
    authority::{
        CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider,
        CommitAuthorityStamp, authority_fenced, model_evidence_fenced,
    },
    error::ShenkoError,
    ids::{BranchId, EntityId},
    object::Digest,
};
use tokio_util::sync::CancellationToken;

pub struct RuntimeAuthority {
    data_dir: PathBuf,
    store: Weak<Store>,
    source_id: String,
    cancel: CancellationToken,
    shutdown_requested: AtomicBool,
    active: AtomicBool,
    recovery: Mutex<Option<String>>,
    model_health: Mutex<Option<(Arc<crate::runtime_model_health::RuntimeModelHealth>, EntityId)>>,
    seen_objects: Arc<shenko_node::ControlObjectMemory>,
}

#[derive(Debug)]
pub struct AuthorityRecoveryRequired(pub String);

impl std::fmt::Display for AuthorityRecoveryRequired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "runtime authority requires reconstruction: {}", self.0)
    }
}
impl std::error::Error for AuthorityRecoveryRequired {}

#[derive(Debug)]
struct RuntimeServiceFailure(&'static str);

impl std::fmt::Display for RuntimeServiceFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for RuntimeServiceFailure {}

pub(crate) fn observation_failure(error: anyhow::Error) -> anyhow::Error {
    error.context(RuntimeServiceFailure("owned runtime observation failed"))
}

pub(crate) fn consumer_failure(error: anyhow::Error) -> anyhow::Error {
    error.context(RuntimeServiceFailure("owned runtime consumer failed"))
}

pub(crate) fn has_storage_failure(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<ShenkoError>()
        .is_some_and(|error| matches!(error, ShenkoError::Storage(_)))
        || error.chain().any(|cause| {
            cause
                .downcast_ref::<ShenkoError>()
                .is_some_and(|error| matches!(error, ShenkoError::Storage(_)))
        })
}

pub(crate) fn requires_reconstruction(error: &anyhow::Error) -> bool {
    error.downcast_ref::<AuthorityRecoveryRequired>().is_some()
        && error.downcast_ref::<RuntimeServiceFailure>().is_none()
        && !has_storage_failure(error)
}

impl RuntimeAuthority {
    pub fn attach(
        data_dir: &Path,
        store: &Arc<Store>,
        cancel: CancellationToken,
    ) -> Result<Arc<Self>> {
        let node = crate::node_sync::open_node(data_dir, store)?;
        let node_id = node
            .local_node_id()?
            .context("runtime Node is not initialized")?;
        let provider = Arc::new(Self {
            data_dir: data_dir.to_owned(),
            store: Arc::downgrade(store),
            source_id: format!("node:{node_id}"),
            cancel,
            shutdown_requested: AtomicBool::new(false),
            active: AtomicBool::new(false),
            recovery: Mutex::new(None),
            model_health: Mutex::new(None),
            seen_objects: Default::default(),
        });
        store.attach_commit_authority(provider.clone())?;
        Ok(provider)
    }

    pub(crate) fn bind_model_health(
        &self, health: Arc<crate::runtime_model_health::RuntimeModelHealth>, runtime: EntityId,
    ) {
        *self.model_health.lock() = Some((health, runtime));
    }

    /// Only an observed ordinary stop uses this entry. A cancellation that
    /// already belongs to a failure/reconstruction is not relabelled by a
    /// later signal. The shared token alone never proves a graceful stop.
    pub(crate) fn request_shutdown(&self) {
        if !self.cancel.is_cancelled() {
            self.shutdown_requested.store(true, Ordering::Release);
        }
        self.cancel.cancel();
    }

    fn admission_cancelled(&self) -> ShenkoError {
        if self.shutdown_requested.load(Ordering::Acquire)
            && self.recovery_required().is_none()
            && let Some(store) = self.store.upgrade()
        {
            return ShenkoError::RuntimeAdmissionClosed {
                writer_incarnation: store.capabilities().incarnation,
            };
        }
        authority_fenced("runtime admission is canceled")
    }

    fn model_is_eligible(&self) -> bool {
        let binding = self.model_health.lock().clone();
        binding.is_none_or(|(health, runtime)| health.is_eligible(runtime))
    }

    fn require_model_eligibility(&self) -> Result<(), ShenkoError> {
        if !self.model_is_eligible() {
            // The gate only withholds new work: a live runtime parks and
            // rechecks eligibility instead of tearing the runtime down.
            return Err(model_evidence_fenced(
                "model usability evidence is absent or expired"));
        }
        Ok(())
    }

    /// Run before constructing any branch-scoped consumer or changing its
    /// controller epoch. A learned canonical result may be projected by a
    /// follower; only the selected runtime may resume a local prepared plan.
    pub fn recover_before_consumers(&self) -> Result<bool> {
        self.recover_before_consumers_with_preparation(true)
    }

    pub fn recover_before_following(&self) -> Result<()> {
        self.recover_before_consumers_with_preparation(false).map(|_| ())
    }

    fn recover_before_consumers_with_preparation(&self, allow_preparation: bool) -> Result<bool> {
        let result = self.recover_before_consumers_inner(allow_preparation);
        match result {
            Ok(forked) => {
                // A successful retained-result recovery/fork resolved any
                // startup authority retry. No live consumer exists yet.
                if !self.active.load(Ordering::Acquire) {
                    self.recovery.lock().take();
                }
                Ok(forked)
            }
            Err(error) => self.finish_result(Err(error)).map(|()| false),
        }
    }

    fn recover_before_consumers_inner(&self, allow_preparation: bool) -> Result<bool> {
        let store = self
            .store
            .upgrade()
            .context("authority Store was disposed")?;
        let checkpoint = || crate::node_sync::check_selection(&self.cancel);
        checkpoint()?;
        let node = crate::node_sync::open_node(&self.data_dir, &store)?;
        let guard = node.reserve_authority()?;
        let snapshot = guard.snapshot().clone();
        let selected_here = !is_availability(&snapshot)
            && snapshot
                .fence
                .as_ref()
                .is_some_and(|fence| fence.leader_id == snapshot.node_id);
        drop(guard);
        checkpoint()?;
        let mut node = crate::node_sync::open_node(&self.data_dir, &store)?;
        let mut unresolved = None;
        // Continue after the actions whose final outcome is recorded. If this
        // Node's log holds another entry there, one of the two databases was
        // replaced: compare everything.
        let known = store.control_recovery_progress()?;
        let after = match &known {
            Some((index, grant_id)) if node.committed_grant_id(*index)?.as_ref() == Some(grant_id) => *index,
            _ => 0,
        };
        let mut settled = None;
        let mut retained_through = None;
        // An action of another subject is not examined here, so the record
        // stops before it.
        let mut skipped = false;
        let mut visited = 0_u64;
        let mut already_settled = 0_u64;
        let scan = shenko_store::timing::Phase::new("node.recovery.admissions");
        let result = node.visit_committed_admissions(after, |index, grant| {
            checkpoint()?;
            visited += 1;
            if grant.admission.subject_id != snapshot.identity.agent_id {
                skipped = true;
                return Ok(());
            }
            let current_branch = grant.admission.branch_id.0 == snapshot.identity.branch_id.0;
            let settled_outcome = store.settled_control_recovery(&grant)?;
            checkpoint()?;
            let outcome = match settled_outcome {
                Some(outcome) => {
                    already_settled += 1;
                    outcome
                }
                // follower 不接管旧计划，也不把当前分支的债务当成终局。
                // 已持久化的同一笔债务留给当选者复核，避免反复读取整份闭包。
                None if !allow_preparation && current_branch && store.control_reconciliation_retained(&grant)? => {
                    shenko_store::ControlRecoveryOutcome::ReconciliationRequired
                }
                None => match store.reconcile_unreplayable_control_admission(&grant,
                    || node.admission_envelope(&grant.admission.payload_ref)) {
                    Ok(Some(outcome)) => outcome,
                    Ok(None) | Err(_) => match node.admission_objects(&grant.admission.payload_ref) {
                        Ok(objects) => store.recover_control_admission(&grant, &objects, allow_preparation && selected_here && current_branch)?,
                        Err(error) => store.retain_unreadable_control_admission(&grant, error)?,
                    },
                },
            };
            if current_branch && outcome == shenko_store::ControlRecoveryOutcome::ReconciliationRequired {
                unresolved.get_or_insert_with(|| grant.grant_id.clone());
            }
            if !skipped {
                if unresolved.is_none() {
                    settled = Some((index, grant.grant_id));
                } else {
                    retained_through = Some((index, grant.grant_id));
                }
            }
            Ok(())
        });
        drop(scan);
        tracing::debug!(after, visited, already_settled, failed = result.is_err(), "control recovery admission scan finished");
        result?;
        checkpoint()?;
        if let Some((index, grant_id)) = settled {
            store.record_control_recovery_progress(index, &grant_id)?;
        }
        let owns_current_branch = allow_preparation && (selected_here || is_availability(&snapshot));
        let mut local_preparation = false;
        if unresolved.is_none() && owns_current_branch && !self.active.load(Ordering::Acquire) {
            tracing::debug!("control recovery resuming prepared step commits");
            checkpoint()?;
            let prepared = measure("node.recovery.prepared", || {
                store.resume_prepared_step_commits(snapshot.identity.agent_id, checkpoint)
            })?;
            tracing::debug!(applied = prepared.applied, superseded = prepared.superseded, unresolved = prepared.unresolved.len(),
                "control recovery prepared step commits processed");
            if let Some(debt) = prepared.unresolved.into_iter().next() {
                local_preparation = debt.grant_id.is_none();
                unresolved = Some(debt.grant_id.unwrap_or_else(|| format!("prepared:{}", debt.action_id)));
            }
        }
        checkpoint()?;
        if let Some(grant_id) = unresolved.filter(|_| owns_current_branch) {
            if let Some(component) = snapshot.component.as_ref() {
                node.relinquish_component_if_current(component,
                    &format!("original prepared transition requires a new component branch: {grant_id}"))?;
                return Err(AuthorityRecoveryRequired(
                    "component coordinator retired its blocked origin; a fresh full agreement is required".into(),
                ).into());
            }
            // Stable across a crash between the Node fact, Store fork and
            // Node identity projection. Root's exact receipt repair finishes
            // only this parent→child transition on reopen.
            let branch_id = EntityId::derived(
                "unmaterialized-control-branch-v1",
                format!("{}:{grant_id}", snapshot.identity.branch_id).as_bytes(),
            );
            let reason = if local_preparation {
                format!("local prepared transition recovery unavailable: {grant_id}")
            } else {
                format!("selected-plan recovery unavailable: {grant_id}")
            };
            node.open_availability_branch_if_current(
                branch_id,
                Some(snapshot.identity.agent_id),
                &reason,
                &snapshot,
            )?;
            drop(node);
            let reservation = Node::open(&self.data_dir.join("node"))?.reserve_authority()?;
            let current = reservation.snapshot();
            if current.identity != snapshot.identity
                || current.term != snapshot.term
                || current.configuration != snapshot.configuration
                || current.fence != snapshot.fence
                || current.component_revision != snapshot.component_revision
                || current.component != snapshot.component
                || serde_json::to_value(&current.branch)? != serde_json::to_value(&snapshot.branch)?
                || !(is_availability(current) || current.fence.as_ref()
                    .is_some_and(|fence| fence.leader_id == current.node_id))
            {
                return Err(AuthorityRecoveryRequired(
                    "selected primary changed before its recovery fork".into(),
                )
                .into());
            }
            reservation.validate_availability_branch(branch_id)?;
            let (parent, _) = store.load_subject(snapshot.identity.agent_id)?;
            anyhow::ensure!(
                parent.branch_id.0 == snapshot.identity.branch_id.0,
                "Store branch changed before selected-plan recovery"
            );
            let fork = store.fork_subject_branch_under(&parent, BranchId(branch_id.0), &reason,
                reservation.installation_permit())?;
            let head = store.load_subject(snapshot.identity.agent_id)?.0;
            reservation.project_subject_branch(&shenko_node::SubjectBranchProjection {
                parent: snapshot.identity.clone(),
                branch_id,
                store_commit: fork.created_commit,
                fork_receipt: head
                    .branch_origin
                    .context("recovery fork receipt missing")?,
            })?;
            // 只有 Store fork 和 Node 分支投影都已落盘，原分支的债务才可越过。
            if let Some((index, grant_id)) = retained_through {
                store.record_control_recovery_progress(index, &grant_id)?;
            }
            return Ok(true);
        }
        Ok(false)
    }

    pub fn activate(&self) -> Result<()> {
        let store = self
            .store
            .upgrade()
            .context("authority Store was disposed")?;
        let agent = store
            .get_existing_agent_id()?
            .context("authority has no subject")?;
        let (head, _) = store.load_subject(agent)?;
        store.activate_runtime_authority(&head)?;
        self.active.store(true, Ordering::Release);
        Ok(())
    }

    /// Called only after the ordinary host cleanup. The next owned Start
    /// reconstructs every branch-scoped service from durable facts.
    pub fn recovery_required(&self) -> Option<AuthorityRecoveryRequired> {
        self.recovery.lock().clone().map(AuthorityRecoveryRequired)
    }

    pub fn finish_result(&self, result: Result<()>) -> Result<()> {
        // A storage failure remains a storage failure; restarting authority
        // must not hide a closed or corrupt ledger behind a network retry.
        if self
            .store
            .upgrade()
            .is_some_and(|store| !store.ledger.writer_is_open())
        {
            let failure = ShenkoError::storage(
                "the Store writer closed during runtime work; its original failure requires recovery",
            );
            return match result {
                Ok(()) => Err(failure.into()),
                Err(error) => Err(error.context(failure)),
            };
        }
        if result.as_ref().err().is_some_and(|error| {
            has_storage_failure(error)
                || error.downcast_ref::<RuntimeServiceFailure>().is_some()
        }) {
            return result;
        }
        match self.recovery_required() {
            Some(recovery) => match result {
                Ok(()) => Err(recovery.into()),
                Err(error) => Err(error.context(recovery)),
            },
            None => result,
        }
    }

    fn request_recovery(&self, reason: impl Into<String>) {
        if self.active.load(Ordering::Acquire) {
            self.recovery.lock().get_or_insert_with(|| reason.into());
            self.cancel.cancel();
        }
    }

    fn failure(&self, error: anyhow::Error, term: u64) -> ShenkoError {
        let recover = match error.downcast_ref::<ControlAdmissionError>() {
            Some(ControlAdmissionError::Superseded(reason)) => {
                return shenko_types::authority::admission_superseded(reason.clone());
            }
            Some(
                ControlAdmissionError::AuthorityUnavailable(_)
                | ControlAdmissionError::QuorumUnavailable(_)
                | ControlAdmissionError::RecoveryRequired { .. },
            ) => true,
            Some(ControlAdmissionError::ExistingAdmission { original }) => {
                // Node 已验证原授权的动作或决策位置。共享前驱只会返回 Superseded。
                // Conflicting payloads produced by this same authority remain
                // errors: restarting must not hide a malformed proposal.
                serde_json::from_value::<ControlEntry>(original.proof.clone())
                    .is_ok_and(|entry| entry.term < term)
            }
            None => false,
        };
        if recover {
            let reason = error.to_string();
            if !self.active.load(Ordering::Acquire) {
                self.recovery.lock().get_or_insert_with(|| reason.clone());
            }
            self.request_recovery(reason.clone());
            authority_fenced(reason)
        } else {
            ShenkoError::other(format!(
                "commit authority refused the immutable action: {error:#}"
            ))
        }
    }
}

struct ReservedAuthority {
    _reservation: NodeAuthorityGuard,
    stamp: Option<CommitAuthorityStamp>,
}

impl CommitAuthorityGuard for ReservedAuthority {
    fn stamp(&self) -> Option<&CommitAuthorityStamp> {
        self.stamp.as_ref()
    }

    fn installation_permit(&self) -> Option<&shenko_types::installation::InstallationPermit> {
        self._reservation.installation_permit()
    }
}

fn is_availability(snapshot: &shenko_node::NodeAuthoritySnapshot) -> bool {
    snapshot.is_current_availability()
}

impl CommitAuthorityProvider for RuntimeAuthority {
    fn source_id(&self) -> &str {
        &self.source_id
    }

    fn prepare(
        &self,
        admission: &CommitAdmission,
    ) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
        // 仅在本次调用还不可能把提案交给 Node 时标记。开始 propose 后的失败
        // 可能已经留下持久轮次或获选值，必须保留原准备以便对账。
        let not_submitted = |error| ShenkoError::AdmissionNotSubmitted(Box::new(error));
        self.require_model_eligibility().map_err(not_submitted)?;
        if self.active.load(Ordering::Acquire) && self.cancel.is_cancelled() {
            return Err(not_submitted(self.admission_cancelled()));
        }
        let reservation = measure("authority.snapshot", || {
            Node::open(&self.data_dir.join("node")).and_then(Node::reserve_authority)
        })
        .map_err(|error| not_submitted(self.failure(error, 0)))?;
        let snapshot = reservation.snapshot();
        let term = snapshot.term;
        let isolated = is_availability(snapshot);
        let matches = admission.subject_id == snapshot.identity.agent_id
            && admission.branch_id.0 == snapshot.identity.branch_id.0;
        drop(reservation);
        if !matches {
            return Err(not_submitted(authority_fenced(
                "admission belongs to another actual Node branch",
            )));
        }
        if isolated {
            let store = self.store.upgrade().ok_or_else(|| not_submitted(authority_fenced("authority Store was disposed")))?;
            crate::node_sync::confirm_component_authority(&self.data_dir, &store, &self.cancel)
                .map_err(|error| not_submitted(self.failure(error, term)))?;
            return Ok(None);
        }
        let store = self
            .store
            .upgrade()
            .ok_or_else(|| not_submitted(authority_fenced("authority Store was disposed")))?;
        // An action adds a few objects to a graph this Node has verified
        // before. Read and carry only what it lacks; it verifies the closure
        // itself before it orders the action.
        let mut objects = measure("authority.closure", || {
            let mut node = Node::open_timed(&self.data_dir.join("node"), shenko_store::timing::Phase::new)?;
            node.share_object_memory(self.seen_objects.clone());
            store.admission_closure(&admission.payload_ref, |reference| node.admission_subtree_held(reference))
        }).map_err(|error| not_submitted(self.failure(error, term)))?;
        let digests: Vec<_> = objects.iter().map(|object| object.digest.clone()).collect();
        let held = measure("authority.held", || {
            let mut node = Node::open_timed(&self.data_dir.join("node"), shenko_store::timing::Phase::new)?;
            node.share_object_memory(self.seen_objects.clone());
            measure("authority.held.read", || node.held_object_digests(&digests))
        })
        .map_err(|error| not_submitted(self.failure(error, term)))?;
        objects.retain(|object| !held.contains(&object.digest));
        let grant = measure("authority.propose", || {
            crate::node_sync::commit_admission(
                &self.data_dir,
                &store,
                admission,
                store.read_admission_objects(objects),
                self.seen_objects.clone(),
                &self.cancel,
            )
        })
        .map_err(|error| self.failure(error, term))?;
        if grant.replayed && self.active.load(Ordering::Acquire) {
            self.request_recovery(
                "an original chosen action must be recovered before new runtime work",
            );
            return Err(authority_fenced(
                "a replayed grant cannot renew a live dispatch",
            ));
        }
        Ok(Some(grant))
    }

    fn action_unmaterialized(&self, grant: &CommitAuthorityGrant) {
        // An orderly shutdown has already revoked fresh admissions and is
        // joining every writer. While the Store writer is still healthy, a
        // chosen action that did not land is a durable Node control-log fact
        // the next Start reconstructs; requesting recovery here would only
        // relabel the clean stop as a failure and exit 1. A closed writer is
        // a storage failure that still requires reconstruction.
        if self.shutdown_requested.load(Ordering::Acquire)
            && self.store.upgrade().is_none_or(|store| store.ledger.writer_is_open())
        {
            tracing::debug!(grant_id = %grant.grant_id,
                "chosen action unapplied during orderly shutdown; next start reconstructs it");
            return;
        }
        self.request_recovery(format!(
            "chosen action {} has no local applied marker",
            grant.grant_id
        ));
    }

    fn acquire(
        &self,
        grant: Option<&CommitAuthorityGrant>,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.acquire_reserved(grant, None, false)
    }

    fn acquire_installed(&self, grant: Option<&CommitAuthorityGrant>,
        permit: shenko_types::installation::InstallationPermit,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.acquire_reserved(grant, Some(permit), false)
    }

    fn acquire_operator_reconciliation(&self, permit: Option<shenko_types::installation::InstallationPermit>)
        -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.acquire_reserved(None, permit, true)
    }
}

impl RuntimeAuthority {
    fn acquire_reserved(&self, grant: Option<&CommitAuthorityGrant>,
        permit: Option<shenko_types::installation::InstallationPermit>,
        operator_reconciliation: bool,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        let replay_requested = grant.is_some_and(|grant| grant.replayed);
        if !replay_requested && !operator_reconciliation {
            self.require_model_eligibility()?;
        }
        let path = self.data_dir.join("node");
        let reservation = match permit {
            Some(permit) => Node::open_under(&path, Some(&permit))
                .and_then(|node| node.reserve_authority_under(Some(permit))),
            None => Node::open(&path).and_then(Node::reserve_authority),
        }.map_err(|error| self.failure(error, 0))?;
        let snapshot = reservation.snapshot();
        if let Some(grant) = grant {
            reservation
                .validate_admission_grant(grant)
                .map_err(|error| self.failure(error, snapshot.term))?;
        }
        // The replay bit only requests verification of a historical action.
        // The reserved Node connection above must prove its exact chosen value
        // and actual branch before absent model evidence can be tolerated.
        // A stamp-less guard permits only the Store's separately checked
        // canonical materialization, never a fresh mutation or external send.
        if replay_requested && !self.model_is_eligible() {
            return Ok(Box::new(ReservedAuthority {
                _reservation: reservation,
                stamp: None,
            }));
        }
        let source = if is_availability(snapshot) {
            let store = self
                .store
                .upgrade()
                .ok_or_else(|| authority_fenced("authority Store was disposed"))?;
            let (head, _) = store.load_subject(snapshot.identity.agent_id)?;
            if head.branch_id.0 != snapshot.identity.branch_id.0 || head.branch_origin.is_none() {
                return Err(authority_fenced(
                    "availability authority has no actual retained Store fork",
                ));
            }
            let branch = snapshot
                .branch
                .as_ref()
                .ok_or_else(|| authority_fenced("availability branch missing"))?;
            Some(
                serde_json::json!({"mode": "availability", "identity": snapshot.identity,
                "node_id": snapshot.node_id, "opened_at": branch.opened_at,
                "opening_authority": branch.availability_authority,
                "reconciliation_floor": branch.reconciliation_floor}),
            )
        } else {
            snapshot.fence.as_ref().filter(|fence| fence.leader_id == snapshot.node_id)
                .map(|fence| serde_json::json!({"mode": "quorum", "identity": snapshot.identity,
                    "node_id": snapshot.node_id, "fence": fence, "configuration": snapshot.configuration}))
        };
        let mut stamp = source
            .map(|source| -> Result<CommitAuthorityStamp, ShenkoError> {
                Ok(CommitAuthorityStamp {
                    source_id: self.source_id.clone(),
                    holder_id: snapshot.node_id,
                    subject_id: snapshot.identity.agent_id,
                    branch_id: BranchId(snapshot.identity.branch_id.0),
                    revision: Digest::blake3(&serde_json::to_vec(&source)?),
                })
            })
            .transpose()?;
        if self.active.load(Ordering::Acquire) {
            let store = self
                .store
                .upgrade()
                .ok_or_else(|| authority_fenced("authority Store was disposed"))?;
            let changed = match stamp.as_ref() {
                // The reserved Node already proves loss of fresh authority.
                // Cancellation must not wait behind an unrelated Store writer
                // just to read a binding that cannot restore this absent stamp.
                None => true,
                Some(stamp) => {
                    let binding = store.subject_authority_binding(snapshot.identity.agent_id)?;
                    binding.as_ref().is_none_or(|binding| {
                        binding.stamp != *stamp
                            || binding.writer_incarnation != store.capabilities().incarnation
                    })
                }
            };
            if changed {
                self.request_recovery(
                    "the reserved Node authority or local writer binding changed",
                );
            }
        }
        if self.active.load(Ordering::Acquire) && self.cancel.is_cancelled() {
            // A consumer already inside a pass can reach this reservation
            // after ordinary shutdown revoked fresh admissions. Preserve the
            // same precise refusal as prepare(), rather than manufacturing
            // an absent stamp that looks like loss of the Node authority.
            // Actual source/binding changes above still request recovery;
            // verified historical materialization keeps its stamp-less path.
            if !replay_requested && self.recovery_required().is_none() {
                return Err(self.admission_cancelled());
            }
            stamp = None;
        }
        Ok(Box::new(ReservedAuthority {
            _reservation: reservation,
            stamp,
        }))
    }
}

/// Capture only Start's inputs; credentials stay in memory and are never
/// serialized into the recovery journal or printed as command arguments.
pub fn restart_command(command: &crate::Command) -> Option<crate::Command> {
    let crate::Command::Start {
        port,
        pause_at_start,
        name,
        napcat,
        napcat_account,
        napcat_access_token,
        napcat_admin_qq,
        napcat_file_root,
        napcat_file_host,
        napcat_cli_url,
        channels_config,
        ssh_targets,
        encounter_lan,
    } = command
    else {
        return None;
    };
    Some(crate::Command::Start {
        port: *port,
        pause_at_start: *pause_at_start,
        name: name.clone(),
        napcat: napcat.clone(),
        napcat_account: *napcat_account,
        napcat_access_token: napcat_access_token.clone(),
        napcat_admin_qq: napcat_admin_qq.clone(),
        napcat_file_root: napcat_file_root.clone(),
        napcat_file_host: napcat_file_host.clone(),
        napcat_cli_url: napcat_cli_url.clone(),
        channels_config: channels_config.clone(),
        ssh_targets: ssh_targets.clone(),
        encounter_lan: *encounter_lan,
    })
}

#[cfg(test)]
mod tests {
    include!("runtime_authority_tests.rs");
}
