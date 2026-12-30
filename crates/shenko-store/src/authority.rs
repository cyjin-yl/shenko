//! Source-reserved authority for Store decisions and effect admissions.
//!
//! No concrete election provider is named here. The provider orders immutable
//! admissions outside SQLite and reserves its actual source before this Store
//! takes its write lock. Late evidence does not use this admission path.
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

use parking_lot::RwLock;
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    authority::{CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard,
        CommitAuthorityProvider, CommitAuthorityStamp, authority_fenced,
        is_admission_superseded, is_model_evidence_fenced},
    commit::CommitRef,
    error::ShenkoError,
    ids::{ControllerEpoch, EntityId, RuntimeGeneration},
    inbox::{InboxEvent, InboxEventKind},
    object::ObjectRef,
    subject::{SubjectBranchHead, SubjectMode, SubjectStep},
    task::{TaskOwner, TaskRecord},
};

use crate::{Store, store::{checked_head_mode, read_step, storage_error, validate_step_binding}};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS commit_authority_policy (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), source_id TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS subject_authority_bindings (
 agent_id TEXT PRIMARY KEY, data TEXT NOT NULL, updated_commit_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS control_prepared_transitions (
 action_id TEXT PRIMARY KEY, input_digest TEXT NOT NULL, admission TEXT NOT NULL,
 result_commit TEXT NOT NULL, transition_ref TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS control_materializations (
 conflict_key TEXT PRIMARY KEY, action_id TEXT NOT NULL UNIQUE, data TEXT NOT NULL,
 updated_commit_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS control_recovery_progress (
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), through_index INTEGER NOT NULL, grant_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS control_materializations_subject_seq ON control_materializations(
 json_extract(data,'$.admission.subject_id'), updated_commit_seq DESC
);
CREATE INDEX IF NOT EXISTS control_materializations_result ON control_materializations(
 json_extract(data,'$.logical_result.seq')
) WHERE json_extract(data,'$.logical_result.seq') IS NOT NULL;
"#;

#[derive(Default)]
pub(crate) struct AuthorityRuntime {
    provider: RwLock<Option<Arc<dyn CommitAuthorityProvider>>>,
    // One serial subject. Only a fresh arm interrupted between order and
    // reservation can resume here. On process loss Node owns crash recovery.
    deferred_arm: RwLock<Option<Arc<DeferredArm>>>,
    /// A superseded live process cannot call takeover again and steal back
    /// the new writer's slot. A new Store incarnation explicitly resumes it.
    activated: AtomicBool,
}

struct DeferredArm {
    grant: CommitAuthorityGrant,
    predecessor: ObjectRef,
    request_id: EntityId,
}

pub(crate) fn request_position(previous: &SubjectStep) -> String {
    format!("step/{}/request-after/{}", previous.step_id,
        previous.active_request_id.unwrap_or_else(EntityId::nil))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubjectAuthorityBinding {
    pub schema_version: u32,
    pub stamp: CommitAuthorityStamp,
    pub writer_incarnation: EntityId,
    pub controller_epoch: ControllerEpoch,
    pub software_generation: RuntimeGeneration,
    pub committed_at: CommitRef,
}

/// Generic decision positions and factual read dependencies. Concrete Store
/// boundaries supply them; the authority source only orders these identities.
#[derive(Clone, Default)]
pub(crate) struct AdmissionPosition {
    pub key: String,
    pub aliases: Vec<String>,
    pub reads: Vec<String>,
    pub operation_id: Option<EntityId>,
    pub attempt_id: Option<EntityId>,
    pub arm_request_id: Option<EntityId>,
    pub bind_parent: bool,
    pub expected_tasks: Vec<TaskRecord>,
    /// Rows whose structural authority fields are checked by the boundary
    /// itself; later factual progress need not invalidate that authority.
    pub snapshot_tasks: Vec<TaskRecord>,
    pub expected_steps: Vec<SubjectStep>,
}

pub(crate) fn task_revision_position(task: &TaskRecord) -> String {
    format!("task/{}/revision/{}", task.task_id, task.record_revision.0)
}

pub(crate) fn task_authority_position(task: &TaskRecord) -> String {
    format!("task/{}/authority/{}", task.task_id, task.task_revision.0)
}

/// Retain this value until AFTER the Store transaction commits or rolls back.
pub(crate) struct AuthorityReservation {
    guard: Option<Box<dyn CommitAuthorityGuard>>,
    provider: Option<Arc<dyn CommitAuthorityProvider>>,
    recorded: AtomicBool,
    admission: Option<CommitAdmission>,
    grant: Option<CommitAuthorityGrant>,
    expected_tasks: Vec<TaskRecord>,
    expected_steps: Vec<SubjectStep>,
    recovery: bool,
    /// Only unbound standalone authority keeps the physical permit here;
    /// otherwise the actual provider guard owns it before its Node lock.
    permit: Option<shenko_types::installation::InstallationPermit>,
    /// Yield phase held while `suspend` has released the guard and permit.
    /// Ordinary acquirers wait on it; the bounded renewal may still acquire
    /// the permit. Cleared after `resume` re-acquires the permit.
    yield_guard: Option<shenko_types::installation::InstallationCommit>,
    /// Declared last so provider guard/physical permit retire before CAS
    /// ownership, including action_unmaterialized in our Drop implementation.
    _publication: crate::roots::CasWriteLease,
}

impl AuthorityRuntime {
    pub(crate) fn activated(&self) -> bool {
        self.activated.load(Ordering::Acquire)
    }

    fn reserve(&self, ledger: &crate::ledger::Ledger, operator: bool) -> Result<AuthorityReservation, ShenkoError> {
        let publication = ledger.acquire_cas_publication()?;
        let provider = self.provider.read().clone();
        let mut permit = ledger.acquire_installation(true)?;
        let guard = provider.as_ref().map(|provider| match (operator, permit.take()) {
            (true, permit) => provider.acquire_operator_reconciliation(permit),
            (false, Some(permit)) => provider.acquire_installed(None, permit),
            (false, None) => provider.acquire(None),
        }).transpose()?;
        Ok(AuthorityReservation {
            guard,
            provider, recorded: AtomicBool::new(false), admission: None, grant: None, expected_tasks: Vec::new(), expected_steps: Vec::new(), recovery: false,
            permit, yield_guard: None,
            _publication: publication,
        })
    }

    fn prepare(&self, store: &Store, admission: CommitAdmission,
        publication: crate::roots::CasWriteLease, arm: Option<(EntityId, ObjectRef)>,
        deferred: Option<Arc<DeferredArm>>) -> Result<AuthorityReservation, ShenkoError> {
        let Some(provider) = self.provider.read().clone() else {
            return Ok(AuthorityReservation::unbound(store.ledger.acquire_installation(true)?, publication));
        };
        // Rebuild the whole descriptor from the live head, frozen input,
        // quota claim and original predecessor. Exact equality below includes
        // the sealed action bytes. Never re-propose or turn a replay fresh.
        let grant = match &deferred {
            Some(original) => Some(original.grant.clone()),
            None => crate::timing::measure("authority.order", || provider.prepare(&admission))?,
        };
        if grant.as_ref().is_some_and(|grant| grant.admission != admission) {
            return Err(authority_fenced("authority returned a grant for another immutable action"));
        }
        // 只有 prepare 明确拒绝才证明计划未获选。两次 acquire 的同名错误都
        // 不能触发准备清理或让 dispatcher 重新领取。
        let action_id = admission.action_id;
        let acquire = |grant: Option<&CommitAuthorityGrant>| {
            acquire_ordered(&store.ledger, provider.as_ref(), grant).map_err(|error| {
                if is_admission_superseded(&error) {
                    authority_fenced(format!("authority acquisition failed for {action_id}: {error}"))
                } else { error }
            })
        };
        // 从获选到本地提交只由这一个 reservation 负责缺标记通知，包括首次预留失败。
        let mut reservation = AuthorityReservation { guard: None, provider: Some(provider.clone()),
            recorded: AtomicBool::new(false), admission: Some(admission), grant,
            expected_tasks: Vec::new(), expected_steps: Vec::new(), recovery: false,
            permit: None, yield_guard: None, _publication: publication };
        match acquire(reservation.grant()) {
            Ok(guard) => reservation.guard = Some(guard),
            Err(error) if is_model_evidence_fenced(&error) => {
                let grant = reservation.grant.take();
                if deferred.is_none() && let Some((request_id, predecessor)) = arm
                    && let Some(grant) = grant.filter(|g| !g.replayed)
                {
                    *self.deferred_arm.write() = Some(Arc::new(DeferredArm { grant, predecessor, request_id }));
                }
                return Err(error);
            }
            Err(error) => {
                // 首次预留已释放安装许可。仅为已选领取重新验证历史投影许可，
                // 即使投影成功也只向 dispatcher 返回原停机拒绝。
                if error.is_runtime_admission_closed_for(store.capabilities().incarnation)
                    && let Some(grant) = reservation.grant.as_mut().filter(|g| !g.replayed)
                    && let Some(reference) = store.chosen_claim_reference(&grant.admission)?
                {
                    grant.replayed = true;
                    reservation.guard = Some(acquire(Some(grant))?);
                    store.apply_claim_transition(&reference, &reservation, crate::claim_transition::ClaimApplyMode::Learned)?;
                }
                return Err(error);
            }
        }
        if deferred.is_some() { self.deferred_arm.write().take(); }
        Ok(reservation)
    }
}

const SUPERSEDED_PLAN: &str = "task or ancestor changed before its authority plan was ordered";
const FROZEN_TASK_CHANGED: &str = "task or ancestor changed after its authority plan was frozen";

fn superseded_plan() -> ShenkoError {
    ShenkoError::conflict(SUPERSEDED_PLAN)
}

/// 只允许尚未获准的旧计划重新规划。保留 Store 对外的 Conflict 契约。
pub fn is_superseded_plan(error: &ShenkoError) -> bool {
    is_admission_superseded(error)
        || matches!(error, ShenkoError::Conflict(reason) if reason == SUPERSEDED_PLAN)
}

/// 仅供停止中的消费者判定，不能据此推断操作未发送或已完成。
pub fn is_authority_stop(error: &ShenkoError, incarnation: EntityId) -> bool {
    error.is_runtime_admission_closed_for(incarnation)
        || shenko_types::authority::is_authority_fenced(error)
        || is_superseded_plan(error)
        || matches!(error, ShenkoError::Conflict(reason) if reason == FROZEN_TASK_CHANGED)
}

/// 调用方持有获选动作，负责在未落盘时通知 provider。
fn acquire_ordered(
    ledger: &crate::ledger::Ledger, provider: &dyn CommitAuthorityProvider,
    grant: Option<&CommitAuthorityGrant>,
) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
    crate::timing::measure("authority.installation_wait", || {
        ledger.acquire_installation(grant.is_none_or(|grant| !grant.replayed))
    }).and_then(|permit| crate::timing::measure("authority.acquire", || match permit {
        Some(permit) => provider.acquire_installed(grant, permit),
        None => provider.acquire(grant),
    }))
}

impl AuthorityReservation {
    pub(crate) fn installation_permit(&self) -> Option<&shenko_types::installation::InstallationPermit> {
        self.guard.as_ref().and_then(|guard| guard.installation_permit()).or(self.permit.as_ref())
    }

    pub(crate) fn with_mutation<T, E: From<ShenkoError> + std::fmt::Debug>(
        &self, ledger: &crate::ledger::Ledger, write: impl FnOnce() -> Result<T, E>,
        storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        let result = if self.recovery || self.grant.as_ref().is_some_and(|grant| grant.replayed) {
            ledger.with_maintenance_mutation_owned_under(&self._publication, self.installation_permit(), write, storage_failure)
        } else {
            ledger.with_owned_installation_mutation(&self._publication, self.installation_permit(), true, write, storage_failure)
        };
        // A chosen action that does not land stops the runtime; keep its cause.
        if let (Err(error), Some(grant)) = (&result, &self.grant) && !self.recorded.load(Ordering::Acquire) {
            tracing::warn!(grant_id = %grant.grant_id, ?error, "chosen action was not applied");
        }
        result
    }

    /// Like `with_mutation`, but hands the reservation to `write` so slow,
    /// authority-independent work (CAS sealing) can `suspend` the installation
    /// permit and provider reservation (including the Node authority write
    /// transaction), then `resume` and re-`check` before the durable commit.
    /// The Store write transaction and CAS publication lease stay open across
    /// the suspension and still exclude other Store writers; ownership, expiry
    /// and cancellation semantics are unchanged.
    pub(crate) fn with_suspending_mutation<T, E: From<ShenkoError> + std::fmt::Debug>(
        &mut self, ledger: &crate::ledger::Ledger,
        write: impl FnOnce(&mut Self) -> Result<T, E>,
        storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        let selected = !(self.recovery || self.grant.as_ref().is_some_and(|grant| grant.replayed));
        let open = ledger.begin_installation_mutation(&self._publication, self.installation_permit(), selected)?;
        let result = write(self);
        open.finish(&result, storage_failure);
        // A chosen action that does not land stops the runtime; keep its cause.
        if let (Err(error), Some(grant)) = (&result, &self.grant) && !self.recorded.load(Ordering::Acquire) {
            tracing::warn!(grant_id = %grant.grant_id, ?error, "chosen action was not applied");
        }
        result
    }

    /// Release the installation permit and the provider reservation (its Node
    /// authority write transaction) while slow authority-independent work runs.
    /// The Store write transaction and CAS publication lease stay open, so this
    /// does not admit another Store writer; `resume` and a fresh `check` must
    /// precede the durable commit.
    pub(crate) fn suspend(&mut self) {
        if let Some(guard) = self.guard.take() {
            self.yield_guard = guard.suspend();
        } else if let Some(permit) = self.permit.take() {
            self.yield_guard = Some(permit.suspend_for_yield());
        }
    }

    /// Re-acquire the installation permit and provider reservation after
    /// `suspend`, mirroring the original acquisition. The caller still holds
    /// its Store writer connection, so this must not read the Store; the caller
    /// re-validates the stamp with `check` before committing.
    pub(crate) fn resume(&mut self, ledger: &crate::ledger::Ledger) -> Result<(), ShenkoError> {
        let selected = self.grant.as_ref().is_none_or(|grant| !grant.replayed);
        let yielded = self.yield_guard.is_some();
        let permit = crate::timing::measure("authority.installation_wait", || {
            if yielded {
                ledger.acquire_installation_after_yield(selected)
            } else {
                ledger.acquire_installation(selected)
            }
        })?;
        let provider = self.provider.clone();
        let grant = self.grant.clone();
        match (provider, permit) {
            (Some(provider), Some(permit)) => {
                let guard = crate::timing::measure("authority.acquire", || {
                    provider.acquire_installed_resumed(grant.as_ref(), permit)
                })?;
                self.guard = Some(guard);
            }
            (Some(provider), None) => {
                let guard = crate::timing::measure("authority.acquire", || {
                    provider.acquire(grant.as_ref())
                })?;
                self.guard = Some(guard);
            }
            (None, permit) => { self.permit = permit; }
        }
        // Clear the yield phase only after the permit and guard are held
        // again, so ordinary acquirers cannot take the permit in between.
        self.yield_guard = None;
        Ok(())
    }

    pub(crate) fn admission(&self) -> Option<&CommitAdmission> {
        self.admission.as_ref()
    }

    pub(crate) fn grant(&self) -> Option<&CommitAuthorityGrant> {
        self.grant.as_ref()
    }

    pub(crate) fn with_read_conditions(mut self, tasks: Vec<TaskRecord>, steps: Vec<SubjectStep>) -> Self {
        self.expected_tasks = tasks;
        self.expected_steps = steps;
        self
    }

    /// Before consumers start, a new process may finish its predecessor's
    /// durably prepared S1 using a newly checked primary reservation. This
    /// bypasses only the old process incarnation, never the head/read checks.
    pub(crate) fn prepared_recovery(mut self) -> Self {
        self.recovery = true;
        self
    }

    /// Capture absence without rereading the source. An adapter attached
    /// afterward must not upgrade this unordered action into a guarded one;
    /// the final transaction will reject its new durable required policy.
    fn unbound(permit: Option<shenko_types::installation::InstallationPermit>,
        publication: crate::roots::CasWriteLease) -> Self {
        Self { guard: None, provider: None, recorded: AtomicBool::new(false),
            admission: None, grant: None, expected_tasks: Vec::new(), expected_steps: Vec::new(), recovery: false, permit,
            yield_guard: None, _publication: publication }
    }

    pub(crate) fn check(
        &self, conn: &Connection, incarnation: EntityId, subject: Option<EntityId>,
    ) -> Result<(), ShenkoError> {
        self.check_read_set(conn, incarnation, subject, None)
    }

    /// 仅对当前原生动作显式允许识别尚未在本地排序的祖先推进。
    /// 即使只变了祖先，也必须拒绝原写入，由调用点处置自己的准备记录。
    pub(crate) fn check_read_set(
        &self, conn: &Connection, incarnation: EntityId, subject: Option<EntityId>,
        local_target: Option<EntityId>,
    ) -> Result<(), ShenkoError> {
        let required: Option<String> = conn.query_row(
            "SELECT source_id FROM commit_authority_policy WHERE singleton=1", [], |r| r.get(0),
        ).optional().map_err(storage_error)?;
        if required.is_none() && self.guard.is_none() { return Ok(()) }
        let stamp = self.guard.as_ref().and_then(|guard| guard.stamp())
            .ok_or_else(|| authority_fenced("no reserved current authority for this Store"))?;
        if required.as_deref() != Some(stamp.source_id.as_str())
            || subject.is_some_and(|subject| subject != stamp.subject_id)
        {
            return Err(authority_fenced("authority source or subject binding changed"));
        }
        let binding = read_binding(conn, stamp.subject_id)?;
        if !self.recovery && binding.as_ref().is_none_or(|binding|
            binding.stamp != *stamp || binding.writer_incarnation != incarnation)
        {
            return Err(authority_fenced("the writer or its authority commitment was superseded"));
        }
        let raw: String = conn.query_row(
            "SELECT data FROM subject_branch_heads WHERE agent_id=?1",
            [stamp.subject_id.to_string()], |r| r.get(0),
        ).map_err(storage_error)?;
        let head: SubjectBranchHead = serde_json::from_str(&raw)?;
        if head.branch_id != stamp.branch_id
            || !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
            || (!self.recovery && binding.as_ref().is_none_or(|binding|
                head.controller_epoch != binding.controller_epoch
                    || head.software_generation != binding.software_generation))
        {
            return Err(authority_fenced("the active branch, epoch or software generation changed"));
        }
        if let Some(admission) = &self.admission
            && (admission.subject_id != head.agent_id || admission.branch_id != head.branch_id
                || admission.expected_parent.is_some_and(|parent| parent != head.committed_at)
                || admission.controller_epoch != head.controller_epoch
                || admission.software_generation != head.software_generation
                || admission.expected_head_revision.is_some_and(|revision| revision != head.record_revision))
        {
            return Err(authority_fenced("the ordered action no longer names this Store predecessor"));
        }
        let mut ancestor_change = None;
        for expected in &self.expected_tasks {
            let raw: String = conn.query_row("SELECT data FROM tasks WHERE task_id=?1",
                [expected.task_id.to_string()], |row| row.get(0)).map_err(storage_error)?;
            let current: TaskRecord = serde_json::from_str(&raw)?;
            if serde_json::to_value(&current)? != serde_json::to_value(expected)? {
                if self.grant.is_none() && !self.recovery
                    && let Some(change) = crate::control_predecessor::task_preparation_change(head.agent_id, expected, &current)
                {
                    let Some(admission) = &self.admission else { return Err(change); };
                    // 隔离分支由当前事务排序。只接受读依赖中仍有效的同一祖先，
                    // 继续核对其余读集，不能掩盖目标变更、取消或已落盘的动作。
                    if let Some(target) = local_target
                        && self.expected_tasks.first().is_some_and(|task| task.task_id == target)
                        && expected.task_id != target && !current.is_terminal() && current.abort_request.is_none()
                        && admission.required_unconsumed.contains(&task_revision_position(expected))
                        && !admission_materialized(conn, admission)? && !admission_applied(conn, admission)?
                    {
                        ancestor_change = Some(change);
                        continue;
                    }
                }
                return Err(ShenkoError::conflict(FROZEN_TASK_CHANGED));
            }
        }
        for expected in &self.expected_steps {
            let current = read_step(conn, &expected.branch_id, expected.step_id)?
                .ok_or_else(|| ShenkoError::not_found("admission subject step"))?;
            if serde_json::to_value(&current)? != serde_json::to_value(expected)? {
                return Err(ShenkoError::conflict("subject step changed after its authority plan was frozen"));
            }
        }
        if let Some(change) = ancestor_change { return Err(change); }
        Ok(())
    }

    /// A learned transition is a factual projection, not a new execution
    /// grant. The provider has verified the original chosen value while its
    /// source reservation remains held. A follower need not be the primary,
    /// but the Store must still be durably bound to that exact source.
    pub(crate) fn check_materialization(&self, conn: &Connection) -> Result<(), ShenkoError> {
        let provider = self.provider.as_ref().ok_or_else(|| authority_fenced("materialization source is absent"))?;
        if self.guard.is_none() || self.grant.as_ref().is_none_or(|grant| !grant.replayed) {
            return Err(authority_fenced("materialization requires a reserved learned grant"));
        }
        let required: Option<String> = conn.query_row(
            "SELECT source_id FROM commit_authority_policy WHERE singleton=1", [], |row| row.get(0),
        ).optional().map_err(storage_error)?;
        if required.as_deref() != Some(provider.source_id()) {
            return Err(authority_fenced("materialization authority source changed"));
        }
        Ok(())
    }

    /// The shared event contains only the frozen logical result. Local proof
    /// and physical receipt stay in the nonreplicated materialization table.
    /// Thus independently applying the same result creates identical history.
    pub(crate) fn record_canonical_admission(
        &self, tx: &Transaction<'_>, local_commit: CommitRef, logical_commit: CommitRef,
        transition_ref: &shenko_types::object::ObjectRef, created_at: chrono::DateTime<chrono::Utc>,
    ) -> Result<(), ShenkoError> {
        let admission = self.admission.as_ref().ok_or_else(|| authority_fenced("canonical admission missing"))?;
        let event = InboxEvent {
            event_id: EntityId::derived("commit-authority-admission-v1", admission.conflict_key.as_bytes()),
            kind: InboxEventKind::SystemEvent, source: "commit-authority".into(), created_at,
            payload: serde_json::json!({"kind":"authority.admission_applied", "admission":admission,
                "committed_at":logical_commit, "transition_ref":transition_ref}),
        };
        if admission_applied(tx, admission)? {
            let original: String = tx.query_row("SELECT data FROM inbox_events WHERE event_id=?1",
                [event.event_id.to_string()], |row| row.get(0)).map_err(storage_error)?;
            if serde_json::from_str::<serde_json::Value>(&original)? != serde_json::to_value(&event)? {
                return Err(ShenkoError::conflict("canonical admission result differs from imported source fact"));
            }
        } else {
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at)
                VALUES(?1,?2,'system_event','commit-authority',1,?3,?4)",
                params![event.event_id.to_string(), admission.subject_id.to_string(),
                    serde_json::to_string(&event)?, created_at.to_rfc3339()]).map_err(storage_error)?;
        }
        if !admission_materialized(tx, admission)? {
            tx.execute("INSERT INTO control_materializations(conflict_key,action_id,data,updated_commit_seq)
                VALUES(?1,?2,?3,?4)", params![admission.conflict_key, admission.action_id.to_string(),
                serde_json::to_string(&serde_json::json!({"admission":admission, "grant":self.grant,
                    "committed_at":local_commit, "logical_result":logical_commit, "transition_ref":transition_ref}))?,
                local_commit.seq.0 as i64]).map_err(storage_error)?;
        }
        Ok(())
    }

    /// The admission fact and the effect marker share this commit. A replayed
    /// provider grant is retained but cannot create fresh permission to send.
    pub(crate) fn record_admission(
        &self, tx: &Transaction<'_>, commit: CommitRef,
    ) -> Result<bool, ShenkoError> {
        let Some(admission) = &self.admission else { return Ok(false) };
        let event_id = EntityId::derived("commit-authority-admission-v1", admission.conflict_key.as_bytes());
        let existing = admission_applied(tx, admission)?;
        if !existing {
            let event = InboxEvent {
                event_id, kind: InboxEventKind::SystemEvent, source: "commit-authority".into(),
                created_at: chrono::Utc::now(),
                payload: serde_json::json!({"kind": "authority.admission_applied", "admission": admission,
                    "grant": self.grant, "committed_at": commit}),
            };
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
                VALUES(?1,?2,'system_event','commit-authority',1,?3)",
                params![event_id.to_string(), admission.subject_id.to_string(), serde_json::to_string(&event)?],
            ).map_err(storage_error)?;
        }
        // This local receipt is deliberately absent from cognition exports.
        // A replicated source event cannot create local materialization.
        if !admission_materialized(tx, admission)? {
            tx.execute("INSERT INTO control_materializations(conflict_key,action_id,data,updated_commit_seq)
                VALUES(?1,?2,?3,?4)", params![admission.conflict_key, admission.action_id.to_string(),
                serde_json::to_string(&serde_json::json!({"admission":admission, "grant":self.grant, "committed_at":commit}))?,
                commit.seq.0 as i64]).map_err(storage_error)?;
        }
        Ok(existing || self.grant.as_ref().is_some_and(|grant| grant.replayed))
    }

    /// Call only after the enclosing SQLite COMMIT succeeded. Merely staging
    /// a receipt does not survive a later SQL error or failed commit.
    pub(crate) fn materialized(&self) { self.recorded.store(true, Ordering::Release); }

}

impl Drop for AuthorityReservation {
    fn drop(&mut self) {
        if !self.recorded.load(Ordering::Acquire)
            && let (Some(provider), Some(grant)) = (&self.provider, &self.grant)
        { provider.action_unmaterialized(grant); }
    }
}

/// One admission object's payload, verified at the moment it is produced.
fn read_admission_object(
    cas: &crate::cas::ContentStore,
    reference: shenko_types::object::ObjectRef,
) -> anyhow::Result<shenko_types::authority::CommitAdmissionObject> {
    let bytes = cas.read_object(&reference.digest)?;
    anyhow::ensure!(bytes.len() as u64 == reference.bytes
        && shenko_types::object::Digest::blake3(&bytes) == reference.digest,
        "admission CAS object does not match its declared identity");
    Ok(shenko_types::authority::CommitAdmissionObject { reference, bytes })
}

impl Store {
    /// Attach the real source before starting any decision/dispatch consumers.
    /// The durable marker survives reopen; absent adapters subsequently fail
    /// closed for control while independent evidence ingress remains usable.
    pub fn attach_commit_authority(
        &self, provider: Arc<dyn CommitAuthorityProvider>,
    ) -> Result<(), ShenkoError> {
        if provider.source_id().is_empty() {
            return Err(authority_fenced("authority source identity is empty"));
        }
        let publication = self.ledger.acquire_cas_publication()?;
        let permit = self.ledger.acquire_installation(true)?;
        let guard = match permit {
            Some(permit) => provider.acquire_installed(None, permit)?,
            None => provider.acquire(None)?,
        };
        let mut installed = self.ledger.authority.provider.write();
        if installed.as_ref().is_some_and(|old| old.source_id() != provider.source_id()) {
            return Err(authority_fenced("a different authority source is already attached"));
        }
        self.ledger.with_owned_installation_mutation(&publication, guard.installation_permit(), true, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            let source: Option<String> = tx.query_row(
                "SELECT source_id FROM commit_authority_policy WHERE singleton=1", [], |row| row.get(0),
            ).optional().map_err(storage_error)?;
            if source.as_ref().is_some_and(|source| source != provider.source_id()) {
                return Err(authority_fenced("this ledger is bound to another authority source"));
            }
            if source.is_none() {
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute("INSERT INTO commit_authority_policy VALUES(1,?1)", [provider.source_id()])
                    .map_err(storage_error)?;
                self.ledger.record_commit(&tx, seq, 1)?;
            }
            tx.commit().map_err(storage_error)?;
            Ok(())
        }, |error| matches!(error, ShenkoError::Storage(_)))?;
        *installed = Some(provider);
        drop(guard);
        Ok(())
    }

    pub(crate) fn reserve_authority(&self) -> Result<AuthorityReservation, ShenkoError> {
        self.ledger.authority.reserve(&self.ledger, false)
    }

    pub(crate) fn reserve_operator_reconciliation(&self) -> Result<AuthorityReservation, ShenkoError> {
        self.ledger.authority.reserve(&self.ledger, true)
    }

    /// Identity only, never dispatch permission. The normal arm transaction
    /// rechecks the exact grant, current writer, step and immutable payload.
    pub fn deferred_subject_arm(&self, previous: &SubjectStep) -> Option<(EntityId, EntityId)> {
        let pending = self.ledger.authority.deferred_arm.read();
        let arm = pending.as_ref()?;
        let admission = &arm.grant.admission;
        if admission.branch_id != previous.branch_id || admission.conflict_key != request_position(previous) {
            return None;
        }
        Some((arm.request_id, admission.attempt_id?))
    }

    /// Seal the proposal before network consensus. The caller must revalidate
    /// all expected rows in its final Store transaction under the reservation.
    pub(crate) fn reserve_admission<T: Serialize>(
        &self, head: &SubjectBranchHead, position: AdmissionPosition, payload: &T,
    ) -> Result<AuthorityReservation, ShenkoError> {
        self.reserve_admission_with_predecessor(head, position, payload, None)
    }

    pub(crate) fn reserve_admission_with_predecessor<T: Serialize>(
        &self, head: &SubjectBranchHead, mut position: AdmissionPosition, payload: &T,
        prepared_predecessor: Option<ObjectRef>,
    ) -> Result<AuthorityReservation, ShenkoError> {
        if self.ledger.authority.provider.read().is_none() { return self.reserve_authority(); }
        {
            let current = self.reserve_authority()?;
            current.check(&self.ledger.conn.lock(), self.capabilities.incarnation, Some(head.agent_id))?;
        }
        let publication = self.ledger.acquire_cas_publication()?;
        position.aliases.sort(); position.aliases.dedup();
        position.reads.sort(); position.reads.dedup();
        let deferred = position.arm_request_id.and_then(|_| self.ledger.authority.deferred_arm.read().clone());
        let predecessor_ref = match deferred.as_ref().map(|arm| arm.predecessor.clone()).or(prepared_predecessor) {
            Some(reference) => reference,
                // A scoped predecessor freezes exactly this action's typed read
                // dependencies. Rows the boundary itself rechecks stay out of
                // it: the declared scope is the read set, not the whole Store.
            None => self.prepare_control_predecessor_for_admission(
                    head, &position.expected_tasks, &position.expected_steps)?,
        };
        let payload_ref = self.cas.seal_object(&serde_json::to_vec(&serde_json::json!({
            "schema_version": 1, "kind": "store.control_admission", "head": head,
            "source_ledger_id": self.ledger.ledger_id(), "predecessor_ref": predecessor_ref,
            "expected_tasks": position.expected_tasks, "snapshot_tasks": position.snapshot_tasks,
            "expected_steps": position.expected_steps,
            "action": payload,
        }))?, "application/json", "commit-authority", "commit-admission", 1)?.object;
        let mut reservation = self.ledger.authority.prepare(self, CommitAdmission {
            schema_version: 1, subject_id: head.agent_id, branch_id: head.branch_id.clone(),
            action_id: EntityId::derived("commit-admission-action-v1", position.key.as_bytes()),
            conflict_key: position.key, conflict_aliases: position.aliases,
            required_unconsumed: position.reads,
            expected_parent: position.bind_parent.then_some(head.committed_at),
            expected_head_revision: position.bind_parent.then_some(head.record_revision),
            controller_epoch: head.controller_epoch, software_generation: head.software_generation.clone(),
            operation_id: position.operation_id, attempt_id: position.attempt_id, payload_ref,
        }, publication, position.arm_request_id.map(|id| (id, predecessor_ref)), deferred)
            .map_err(|error| if is_admission_superseded(&error) { superseded_plan() } else { error })?;
        reservation.expected_tasks = position.expected_tasks;
        reservation.expected_steps = position.expected_steps;
        Ok(reservation)
    }

    pub(crate) fn has_commit_authority(&self) -> bool {
        self.ledger.authority.provider.read().is_some()
    }

    pub(crate) fn reserve_sealed_admission(
        &self, admission: CommitAdmission, expected_tasks: Vec<TaskRecord>, expected_steps: Vec<SubjectStep>,
    ) -> Result<AuthorityReservation, ShenkoError> {
        self.order_sealed_admission(admission, expected_tasks, expected_steps)?.ok_or_else(superseded_plan)
    }

    /// `None` means the ordered log can never choose this action: a record it
    /// was planned from has moved on. Its preparation is removed here, once
    /// for every action kind.
    pub(crate) fn order_sealed_admission(
        &self, admission: CommitAdmission, expected_tasks: Vec<TaskRecord>, expected_steps: Vec<SubjectStep>,
    ) -> Result<Option<AuthorityReservation>, ShenkoError> {
        let _phase = crate::timing::Phase::bound("canonical.admission", crate::timing::Binding {
            subject_id: Some(admission.subject_id), action_id: Some(admission.action_id),
            operation_id: admission.operation_id, attempt_id: admission.attempt_id,
            ..Default::default()
        });
        // Earlier external sealing must already hold its own publication
        // owner through this transfer; this lease cannot protect a prior seal.
        let publication = self.ledger.acquire_cas_publication()?;
        let mut reservation = match self.ledger.authority.prepare(self, admission.clone(), publication, None, None) {
            Err(error) if is_admission_superseded(&error) => {
                tracing::info!(action_id = %admission.action_id, conflict_key = %admission.conflict_key, %error,
                    "prepared action superseded; planning again from current records");
                self.discard_superseded_preparation(&admission)?;
                return Ok(None);
            }
            reservation => reservation?,
        };
        reservation.expected_tasks = expected_tasks;
        reservation.expected_steps = expected_steps;
        Ok(Some(reservation))
    }

    /// One task write consumes its prior record revision. Ancestors are reads:
    /// siblings may use them concurrently, but a chosen ancestor cancellation
    /// fences every later descendant send even before its Store projection.
    pub(crate) fn task_admission_position(
        &self, task_id: EntityId, key: String,
    ) -> Result<(SubjectBranchHead, AdmissionPosition), ShenkoError> {
        let _phase = crate::timing::Phase::new("canonical.position");
        let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
        let tx = conn.transaction().map_err(storage_error)?;
        let task = crate::child::read_task(&tx, task_id).map_err(storage_error)?
            .ok_or_else(|| ShenkoError::not_found("admission task"))?;
        if task.task_id != task_id {
            return Err(ShenkoError::conflict("admission task identity mismatch"));
        }
        self.task_admission_position_tx(&tx, &task, key)
    }

    /// A multi-task transition freezes every task and ancestor inside the
    /// same read snapshot, before acquiring its one source reservation.
    pub(crate) fn task_admission_position_tx(
        &self, tx: &Transaction<'_>, task: &TaskRecord, key: String,
    ) -> Result<(SubjectBranchHead, AdmissionPosition), ShenkoError> {
        let (head, position) = self.task_recovery_position_tx(tx, task, key)?;
        crate::child::ensure_owner_active(tx, task, &head).map_err(|error|
            ShenkoError::conflict(format!("task branch/owner is not current: {error}")))?;
        Ok((head, position))
    }

    /// Cleanup may park a crashed task whose ancestor is no longer active.
    /// This structural position preserves that ancestor as a read dependency;
    /// it does not establish eligibility to claim or dispatch the task.
    pub(crate) fn task_recovery_position_tx(
        &self, tx: &Transaction<'_>, task: &TaskRecord, key: String,
    ) -> Result<(SubjectBranchHead, AdmissionPosition), ShenkoError> {
        let (head, _) = crate::store::read_subject(tx, task.agent_id)?;
        if !crate::child::task_in_current_branch(tx, task, &head).map_err(|error|
            ShenkoError::conflict(format!("task branch structure is not current: {error}")))?
        {
            return Err(ShenkoError::conflict("task does not belong to the current subject branch"));
        }
        let mut position = AdmissionPosition { key,
            aliases: vec![task_revision_position(task)], expected_tasks: vec![task.clone()],
            ..Default::default() };
        let mut owner = task.owner.clone();
        let mut seen = std::collections::BTreeSet::new();
        while let TaskOwner::Task { id } = owner {
            if !seen.insert(id) || seen.len() > 64 { return Err(ShenkoError::conflict("task owner cycle")); }
            let parent = crate::child::read_task(tx, id).map_err(storage_error)?
                .ok_or_else(|| ShenkoError::not_found("task authority ancestor"))?;
            if parent.task_id != id || parent.agent_id != head.agent_id {
                return Err(ShenkoError::conflict("task authority ancestor identity or subject mismatch"));
            }
            position.reads.push(task_revision_position(&parent));
            owner = parent.owner.clone();
            // The target task is already the first retained record: a
            // self-owning subject root must not add its own record a second
            // time, or its frozen read scope holds duplicate identities.
            if parent.task_id != task.task_id {
                position.expected_tasks.push(parent);
            }
            // The current subject root is the owner-chain boundary. Its
            // genesis representation may own itself; retain its read fence
            // without interpreting that terminal link as a task cycle.
            if id == head.subject_root_task_id { break; }
        }
        Ok((head, position))
    }

    /// One atomic batch consumes every selected task revision. It is never
    /// split into separately committed admissions to fit a provider's limit:
    /// an oversized descriptor must be refused before that source accepts it.
    pub(crate) fn reserve_task_batch_admission<T: Serialize>(
        &self, positions: Vec<(SubjectBranchHead, AdmissionPosition)>,
        key: String, payload: &T,
    ) -> Result<AuthorityReservation, ShenkoError> {
        if self.ledger.authority.provider.read().is_none() { return self.reserve_authority(); }
        let head = positions.first().ok_or_else(|| ShenkoError::conflict("empty task admission batch"))?.0.clone();
        let mut combined = AdmissionPosition { key, bind_parent: true, ..Default::default() };
        let mut tasks = std::collections::BTreeMap::new();
        for (current, position) in positions {
            if serde_json::to_value(&current)? != serde_json::to_value(&head)? {
                return Err(authority_fenced("one task batch must bind one current subject branch"));
            }
            combined.aliases.extend(position.aliases);
            combined.reads.extend(position.reads);
            if position.operation_id.is_some() || position.attempt_id.is_some() {
                return Err(ShenkoError::conflict("task cleanup batch cannot authorize an external attempt"));
            }
            combined.snapshot_tasks.extend(position.snapshot_tasks);
            combined.expected_steps.extend(position.expected_steps);
            for task in position.expected_tasks {
                if let Some(previous) = tasks.get(&task.task_id)
                    && serde_json::to_value(previous)? != serde_json::to_value(&task)?
                {
                    return Err(ShenkoError::conflict("task batch contains inconsistent ancestor snapshots"));
                }
                tasks.insert(task.task_id, task);
            }
        }
        combined.expected_tasks = tasks.into_values().collect();
        self.reserve_admission(&head, combined, payload)
    }

    pub(crate) fn reserve_task_admission<T: Serialize>(
        &self, task_id: EntityId, conflict_key: String, operation_id: EntityId,
        attempt_id: EntityId, payload: &T,
    ) -> Result<AuthorityReservation, ShenkoError> {
        if self.ledger.authority.provider.read().is_none() { return self.reserve_authority(); }
        let (head, mut position) = self.task_admission_position(task_id, conflict_key)?;
        position.operation_id = Some(operation_id);
        position.attempt_id = Some(attempt_id);
        self.reserve_admission(&head, position, payload)
    }

    pub(crate) fn reserve_task_control<T: Serialize>(
        &self, task_id: EntityId, phase: &str, payload: &T,
    ) -> Result<AuthorityReservation, ShenkoError> {
        if self.ledger.authority.provider.read().is_none() { return self.reserve_authority(); }
        let (head, mut position) = self.task_admission_position(task_id, String::new())?;
        let task = position.expected_tasks.first().ok_or_else(|| ShenkoError::not_found("admission task"))?;
        position.key = format!("task/{}/{}/{}", task_id, phase, task.record_revision.0);
        self.reserve_admission(&head, position, payload)
    }

    pub(crate) fn reserve_recovered_admission(
        &self, mut grant: CommitAuthorityGrant,
        expected_tasks: Vec<TaskRecord>, expected_steps: Vec<SubjectStep>,
    ) -> Result<AuthorityReservation, ShenkoError> {
        grant.replayed = true;
        let publication = self.ledger.acquire_cas_publication()?;
        let provider = self.ledger.authority.provider.read().clone()
            .ok_or_else(|| authority_fenced("original admission recovery requires its actual authority source"))?;
        let guard = acquire_ordered(&self.ledger, provider.as_ref(), Some(&grant)).inspect_err(|error| {
            if !is_model_evidence_fenced(error) { provider.action_unmaterialized(&grant); }
        })?;
        Ok(AuthorityReservation { guard: Some(guard), provider: Some(provider), recorded: AtomicBool::new(false), admission: Some(grant.admission.clone()),
            grant: Some(grant), expected_tasks, expected_steps, recovery: true, permit: None, yield_guard: None, _publication: publication })
    }

    /// Reuse the same typed closure verifier as cognition replication. Every
    /// required byte is carried by the quorum's accepted value, including the
    /// original plan needed after a committed-but-unapplied source crash.
    pub fn admission_objects(
        &self, root: &shenko_types::object::ObjectRef,
    ) -> anyhow::Result<Vec<shenko_types::authority::CommitAdmissionObject>> {
        self.admission_objects_excluding(root, &std::collections::HashSet::new())
    }

    /// The verified objects of one admission closure. The walk reads and
    /// checks every object, so a sender does it once: it asks the receiver
    /// which of these it holds, and passes the rest to
    /// [`Self::read_admission_objects`].
    pub fn admission_closure(
        &self, root: &shenko_types::object::ObjectRef,
    ) -> anyhow::Result<Vec<shenko_types::object::ObjectRef>> {
        let (references, missing) = self.collect_closure_references(std::slice::from_ref(root))?;
        anyhow::ensure!(missing.is_empty(), "admission CAS closure is incomplete");
        Ok(references)
    }

    /// Objects of a closure, read one at a time. Every object is length and
    /// digest verified at the moment it is produced, and nothing retains a
    /// second copy of the closure in memory.
    pub fn read_admission_objects(
        &self, objects: Vec<shenko_types::object::ObjectRef>,
    ) -> impl Iterator<Item = anyhow::Result<shenko_types::authority::CommitAdmissionObject>> + '_ {
        objects.into_iter().map(|reference| read_admission_object(&self.cas, reference))
    }

    /// One admission closure, verified and then streamed without the objects
    /// the receiver holds.
    pub fn stream_admission_objects<'a>(
        &'a self,
        root: &shenko_types::object::ObjectRef,
        held: &std::collections::HashSet<shenko_types::object::Digest>,
    ) -> anyhow::Result<
        impl Iterator<Item = anyhow::Result<shenko_types::authority::CommitAdmissionObject>> + 'a,
    > {
        let mut objects = self.admission_closure(root)?;
        objects.retain(|reference| !held.contains(&reference.digest));
        Ok(self.read_admission_objects(objects))
    }

    /// The same verified closure, without the objects whose bytes the
    /// receiver already holds. The closure spans this action's read scope, so
    /// the unheld bytes are that scope's transport cost; a point-lookup probe
    /// decides which ones travel.
    pub fn admission_objects_excluding(
        &self, root: &shenko_types::object::ObjectRef,
        held: &std::collections::HashSet<shenko_types::object::Digest>,
    ) -> anyhow::Result<Vec<shenko_types::authority::CommitAdmissionObject>> {
        self.stream_admission_objects(root, held)?.collect()
    }

    /// Streaming verification of an admission closure when the caller only
    /// checks completeness/integrity and does not ship the raw bytes.
    pub(crate) fn verify_admission_objects(
        &self, root: &shenko_types::object::ObjectRef,
    ) -> anyhow::Result<()> {
        let missing = self.missing_from_closure(std::slice::from_ref(root));
        anyhow::ensure!(missing.is_empty(), "admission CAS closure is incomplete");
        Ok(())
    }

    pub fn subject_authority_binding(
        &self, agent: EntityId,
    ) -> Result<Option<SubjectAuthorityBinding>, ShenkoError> {
        read_binding(&self.ledger.conn.lock(), agent)
    }

    /// One explicit takeover: head/registered step epoch, activation selector,
    /// dispatcher incarnation and immutable authority fact change together.
    /// Original requests, attempts, E1 and task ownership are not erased.
    pub fn activate_runtime_authority(
        &self, expected: &SubjectBranchHead,
    ) -> Result<SubjectBranchHead, ShenkoError> {
        let reservation = self.reserve_authority()?;
        let stamp = reservation.guard.as_ref().and_then(|guard| guard.stamp()).cloned()
            .ok_or_else(|| authority_fenced("current authority cannot be activated"))?;
        if stamp.subject_id != expected.agent_id || stamp.branch_id != expected.branch_id {
            return Err(authority_fenced("authority does not own this actual subject branch"));
        }
        self.ledger.with_owned_installation_mutation(&reservation._publication, reservation.installation_permit(), true, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            let mut head = checked_head_mode(&tx, expected, false)?;
            if !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused) {
                return Err(authority_fenced("handoff or stopped branch requires its own recovery"));
            }
            let source: String = tx.query_row(
                "SELECT source_id FROM commit_authority_policy WHERE singleton=1", [], |r| r.get(0),
            ).map_err(storage_error)?;
            if source != stamp.source_id { return Err(authority_fenced("authority source changed")); }
            let prior = read_binding(&tx, head.agent_id)?;
            if let Some(prior) = &prior {
                if self.ledger.authority.activated.load(Ordering::Acquire)
                    && prior.writer_incarnation != self.capabilities.incarnation
                {
                    return Err(authority_fenced("superseded process cannot reclaim the writer slot"));
                }
                if prior.stamp == stamp && prior.writer_incarnation == self.capabilities.incarnation
                    && prior.controller_epoch == head.controller_epoch
                    && prior.software_generation == head.software_generation
                { return Ok(head); }
            }
            let mut step = read_step(&tx, &head.branch_id, head.next_step_id)?
                .ok_or_else(|| authority_fenced("takeover requires the registered original step"))?;
            validate_step_binding(&head, &step)?;
            let seq = self.ledger.allocate_seq(&tx)?;
            let commit = CommitRef::new(self.ledger.ledger_id(), seq);
            head.controller_epoch = ControllerEpoch(head.controller_epoch.0.checked_add(1)
                .ok_or_else(|| authority_fenced("controller epoch exhausted"))?);
            head.record_revision = head.record_revision.next();
            step.controller_epoch = head.controller_epoch;
            step.record_revision = step.record_revision.next();
            let previous_boundary = crate::runtime_boundary::open_request(&tx, head.agent_id)?;
            if let Some(previous) = &previous_boundary {
                use crate::runtime_boundary::SubjectQuiesceState::{Paused, Requested};
                let accepted = previous.state == Paused && head.mode == SubjectMode::Paused;
                let pending = previous.state == Requested && head.mode == SubjectMode::Active;
                if !(accepted || pending) || previous.generation != head.software_generation
                    || previous.epoch != expected.controller_epoch || previous.closed_at.is_some()
                    || previous.boundary_at.is_some() != accepted
                {
                    return Err(authority_fenced("open pause does not bind the controller being replaced"));
                }
                let mut rebound = previous.clone();
                rebound.epoch = head.controller_epoch;
                rebound.boundary_at = accepted.then_some(commit);
                crate::runtime_boundary::write_request(&tx, &rebound, if accepted { "paused" } else { "requested" }, seq.0)?;
            } else if head.mode == SubjectMode::Paused {
                return Err(authority_fenced("paused controller has no local pause receipt"));
            }
            // Keep the software selector coherent across process takeover.
            // This changes no software closure, slot, origin or route.
            if let Some(mut selector) = crate::activation::read_selector(&tx, head.agent_id)? {
                if selector.generation != head.software_generation {
                    return Err(authority_fenced("software activation must complete before takeover"));
                }
                let revision = selector.selector_revision;
                selector.selector_revision = revision.checked_add(1)
                    .ok_or_else(|| authority_fenced("selector revision exhausted"))?;
                selector.active_epoch = head.controller_epoch.0;
                crate::activation::cas_selector(&tx, revision, &selector)?;
                tx.execute("UPDATE activation_selectors SET updated_commit_seq=?2 WHERE agent_id=?1",
                    params![head.agent_id.to_string(), seq.0 as i64]).map_err(storage_error)?;
            }
            tx.execute("UPDATE subject_branch_heads SET record_revision=?2,data=?3,updated_commit_seq=?4 WHERE agent_id=?1",
                params![head.agent_id.to_string(), head.record_revision.0 as i64, serde_json::to_string(&head)?, seq.0 as i64])
                .map_err(storage_error)?;
            tx.execute("UPDATE subject_steps SET record_revision=?2,data=?3,updated_commit_seq=?4 WHERE step_id=?1",
                params![step.step_id.to_string(), step.record_revision.0 as i64, serde_json::to_string(&step)?, seq.0 as i64])
                .map_err(storage_error)?;
            let binding = SubjectAuthorityBinding { schema_version: 1, stamp: stamp.clone(),
                writer_incarnation: self.capabilities.incarnation, controller_epoch: head.controller_epoch,
                software_generation: head.software_generation.clone(), committed_at: commit };
            tx.execute("INSERT INTO subject_authority_bindings VALUES(?1,?2,?3)
                ON CONFLICT(agent_id) DO UPDATE SET data=excluded.data,updated_commit_seq=excluded.updated_commit_seq",
                params![head.agent_id.to_string(), serde_json::to_string(&binding)?, seq.0 as i64]).map_err(storage_error)?;
            tx.execute("INSERT INTO subject_dispatch_owner VALUES(1,?1) ON CONFLICT(singleton) DO UPDATE SET owner=excluded.owner",
                [self.capabilities.incarnation.to_string()]).map_err(storage_error)?;
            let event = InboxEvent { event_id: EntityId::new(), kind: InboxEventKind::SystemEvent,
                source: "commit-authority".into(), created_at: chrono::Utc::now(),
                payload: serde_json::json!({"kind": "authority.bound", "previous": prior,
                    "previous_boundary": previous_boundary, "binding": binding}) };
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
                VALUES(?1,?2,'system_event','commit-authority',1,?3)",
                params![event.event_id.to_string(), head.agent_id.to_string(), serde_json::to_string(&event)?])
                .map_err(storage_error)?;
            self.ledger.record_commit(&tx, seq, 5)?;
            tx.commit().map_err(storage_error)?;
            self.ledger.authority.activated.store(true, Ordering::Release);
            Ok(head)
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }
}

fn read_binding(conn: &Connection, agent: EntityId) -> Result<Option<SubjectAuthorityBinding>, ShenkoError> {
    let raw: Option<String> = conn.query_row("SELECT data FROM subject_authority_bindings WHERE agent_id=?1",
        [agent.to_string()], |r| r.get(0)).optional().map_err(storage_error)?;
    raw.map(|raw| serde_json::from_str(&raw).map_err(ShenkoError::from)).transpose()
}

/// An exact applied fact is historical and remains readable without a live
/// source reservation. Both the indexed columns and the original JSON agree.
pub(crate) fn admission_applied(conn: &Connection, admission: &CommitAdmission) -> Result<bool, ShenkoError> {
    Ok(applied_admission_event(conn, admission)?.is_some())
}

fn applied_admission_event(conn: &Connection, admission: &CommitAdmission) -> Result<Option<InboxEvent>, ShenkoError> {
    let event_id = EntityId::derived("commit-authority-admission-v1", admission.conflict_key.as_bytes());
    let row: Option<(String, String, String, String)> = conn.query_row(
        "SELECT agent_id,kind,source,data FROM inbox_events WHERE event_id=?1",
        [event_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional().map_err(storage_error)?;
    let Some((agent, kind, source, raw)) = row else { return Ok(None); };
    let event: InboxEvent = serde_json::from_str(&raw)?;
    let original: CommitAdmission = serde_json::from_value(event.payload["admission"].clone())?;
    if agent != admission.subject_id.to_string() || kind != "system_event" || source != "commit-authority"
        || event.event_id != event_id || event.kind != InboxEventKind::SystemEvent
        || event.source != source || original != *admission
        || event.payload["kind"] != "authority.admission_applied"
    { return Err(ShenkoError::conflict("applied admission identity or immutable descriptor differs")); }
    Ok(Some(event))
}

pub(crate) fn admission_materialized(conn: &Connection, admission: &CommitAdmission) -> Result<bool, ShenkoError> {
    let row: Option<(String, String, i64)> = conn.query_row(
        "SELECT action_id,data,updated_commit_seq FROM control_materializations WHERE conflict_key=?1",
        [&admission.conflict_key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).optional().map_err(storage_error)?;
    let Some((action_id, raw, seq)) = row else { return Ok(false); };
    let value: serde_json::Value = serde_json::from_str(&raw)?;
    let original: CommitAdmission = serde_json::from_value(value["admission"].clone())?;
    let commit: CommitRef = serde_json::from_value(value["committed_at"].clone())?;
    let local: String = conn.query_row("SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |row| row.get(0))
        .map_err(storage_error)?;
    if action_id != admission.action_id.to_string() || original != *admission
        || i64::try_from(commit.seq.0).ok() != Some(seq)
    {
        return Err(ShenkoError::conflict("local control materialization identity differs"));
    }
    if commit.ledger_id.to_string() == local {
        return Ok(true);
    }

    // A full SQLite slot copy keeps the predecessor's physical application
    // and commit log under their original identity. A cognition import carries
    // the shared event, but cannot install either of these physical proofs.
    let original_commit_exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM commit_log WHERE ledger_id=?1 AND seq=?2)",
        params![commit.ledger_id.to_string(), seq], |row| row.get(0),
    ).map_err(storage_error)?;
    let event = applied_admission_event(conn, admission)?
        .ok_or_else(|| ShenkoError::conflict("copied control materialization lacks its applied event"))?;
    let matches_original_result = match (value.get("logical_result"), value.get("transition_ref")) {
        (Some(result), Some(reference)) if result.is_object() && reference.is_object() =>
            event.payload.get("committed_at") == Some(result)
                && event.payload.get("transition_ref") == Some(reference),
        (None, None) => event.payload.get("transition_ref").is_none()
            && event.payload["committed_at"] == serde_json::to_value(commit)?,
        _ => false,
    };
    if !original_commit_exists || !matches_original_result {
        return Err(ShenkoError::conflict("copied control materialization differs from its original physical commit or applied event"));
    }
    Ok(true)
}
