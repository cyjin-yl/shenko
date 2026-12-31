//! Canonical native dispatch records a single original send decision.
//!
//! Materialization is never a send permit. Only the live caller that created
//! this preparation may receive `Won`, after a fresh admission and a final
//! current invocation/dispatcher check. Prepared and learned plans retain the
//! original marker and source commit without running any provider.
use std::collections::BTreeMap;

use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    authority::{CommitAdmission, CommitAuthorityGrant},
    commit::{CommitRef, UpdatedEntity},
    error::ShenkoError,
    ids::{EntityId, RecordRevision},
    object::{Digest, ObjectRef},
    operation::{AttemptDispatchStage, AttemptRecord, OperationRecord, OperationState},
    subject::{SubjectBranchHead, SubjectMode},
    task::{RunMode, TaskInvocation, TaskRecord, TaskState},
};

use crate::{
    Store,
    authority::{AuthorityReservation, admission_materialized},
    child::{COGNITION_IMPORTED, NATIVE_SETTLEMENT_ONLY, NativeDispatchTransition, memo_flag},
    control_transition::{
        Cell, MAX_IMAGE_BYTES, NATIVE_ANCESTRY_READ_SCHEMA, NativeAncestry, NativeReadSelector,
        PreparedTransition, RowTransition, RowTransitionInput,
    },
    native_facts::{
        NativeErrorDomain, column, same, source_error, validate_native_ancestry,
        validate_native_ancestry_envelope, validate_native_ancestry_fences,
    },
    store::storage_error,
};

const CODEC: &str = "store-native-dispatch-transition";

pub(crate) fn allows_head_progress(reference: &ObjectRef) -> bool {
    reference.codec.name == CODEC && reference.codec.major == 2
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchPlan {
    invocation: TaskInvocation,
    task: TaskRecord,
    operation: OperationRecord,
    attempt: AttemptRecord,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DispatchTransition {
    rows: RowTransition,
    plan: DispatchPlan,
}

pub(crate) enum DispatchApplyMode {
    /// Constructed only when this same live call inserted the preparation.
    Current,
    Prepared,
    Learned,
}

fn invalid(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::other(format!("invalid canonical native dispatch: {reason}"))
}

fn conflict(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::conflict(format!("canonical native dispatch: {reason}"))
}

impl DispatchPlan {
    fn read_selectors(&self, head: &SubjectBranchHead) -> [NativeReadSelector; 4] {
        let ancestry = NativeAncestry::new(&self.task, head);
        [
            NativeReadSelector::TaskAncestry { ancestry: ancestry.clone(), ordinary_children: false },
            NativeReadSelector::AuthoringSteps { ancestry },
            NativeReadSelector::OriginalOperation { operation_id: self.operation.operation_id },
            NativeReadSelector::OriginalAttempt { attempt_id: self.attempt.attempt_id },
        ]
    }

    fn position(&self) -> String {
        format!("attempt/{}/dispatch", self.attempt.attempt_id)
    }

    fn input_digest(&self, head: &SubjectBranchHead) -> Result<Digest, ShenkoError> {
        Ok(Digest::blake3(&serde_json::to_vec(&(head, self))?))
    }

    fn validate(&self, head: &SubjectBranchHead) -> Result<(), ShenkoError> {
        let ctx = &self.invocation;
        let task = &self.task;
        let operation = &self.operation;
        let attempt = &self.attempt;
        if task.agent_id != head.agent_id
            || task.task_id != ctx.task_id
            || task.task_revision != ctx.task_revision
            || task.abort_request.is_some()
            || task.memos.contains_key(COGNITION_IMPORTED)
            || memo_flag(task, NATIVE_SETTLEMENT_ONLY)
            || !matches!(head.mode, SubjectMode::Active | SubjectMode::Paused)
            || ctx.epoch != head.controller_epoch
            || ctx.software_generation != head.software_generation
            || !matches!(task.state, TaskState::Running { invocation_id, epoch, mode: RunMode::Run, .. }
                if invocation_id == ctx.invocation_id && epoch == ctx.epoch)
            || operation.task_id != task.task_id
            || operation.state != OperationState::InFlight
            || attempt.operation_id != operation.operation_id
            || attempt.invocation_id != ctx.invocation_id
            || attempt.worker_id != ctx.worker_id
            || attempt.node_id != ctx.node_id
            || attempt.epoch != ctx.epoch
            || attempt.dispatch_stage != AttemptDispatchStage::Armed
            || attempt.final_receipt_id.is_some()
        {
            return Err(invalid("task and original armed attempt do not agree"));
        }
        if crate::child::has_native_dispatch(task, ctx, operation.operation_id, attempt.attempt_id)
            .map_err(invalid)?
        {
            return Err(invalid(
                "the original attempt already has a dispatch decision",
            ));
        }
        Ok(())
    }

    fn projection(&self, commit: CommitRef) -> Result<TaskRecord, ShenkoError> {
        let mut task = self.task.clone();
        crate::child::insert_native_dispatch_marker(
            &mut task,
            &self.invocation,
            self.operation.operation_id,
            self.attempt.attempt_id,
            commit,
        )
        .map_err(invalid)?;
        task.record_revision = RecordRevision(
            task.record_revision
                .0
                .checked_add(1)
                .ok_or_else(|| invalid("task revision exhausted"))?,
        );
        task.updated_commit = commit;
        Ok(task)
    }
}

impl DispatchTransition {
    fn original(
        &self,
        name: &str,
        id_column: &str,
        id: EntityId,
        expected: &impl Serialize,
    ) -> Result<(), ShenkoError> {
        let tables = self
            .rows
            .tables
            .iter()
            .filter(|table| table.before.table.name == name)
            .collect::<Vec<_>>();
        let [table] = tables.as_slice() else {
            return Err(invalid(format!("missing unique {name} read condition")));
        };
        if !table.complete_read && !(self.rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA
            && self.plan.read_selectors(&self.rows.original_head).iter()
                .any(|selector| table.read_selector.as_ref() == Some(selector)))
        {
            return Err(invalid(format!("incomplete {name} read condition")));
        }
        let identity = Cell::Text(id.to_string());
        let originals = table
            .before
            .rows
            .values()
            .filter(|row| column(table, row, id_column, invalid).is_ok_and(|cell| cell == &identity))
            .collect::<Vec<_>>();
        let [row] = originals.as_slice() else {
            return Err(invalid("missing unique original row"));
        };
        let Cell::Text(data) = column(table, row, "data", invalid)? else {
            return Err(invalid("original row is not JSON"));
        };
        if serde_json::from_str::<serde_json::Value>(data).map_err(invalid)?
            != serde_json::to_value(expected)?
        {
            return Err(invalid(
                "original row differs from the named dispatch predecessor",
            ));
        }
        Ok(())
    }

    /// A producer cannot smuggle an arbitrary row delta into a send decision.
    /// Exactly the named task receives its original attempt marker; the
    /// operation, attempt, receipts, ownership and invocation remain unchanged.
    fn validate(&self, admission: &CommitAdmission) -> Result<(), ShenkoError> {
        let rows = &self.rows;
        let head = &rows.original_head;
        let plan = &self.plan;
        plan.validate(head)?;
        rows.validate_native_read_selectors(&plan.read_selectors(head))?;
        if rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
            let ancestry = validate_native_ancestry(rows, &plan.task, false)?;
            validate_native_ancestry_fences(admission, &ancestry)?;
        }
        let position = plan.position();
        if !matches!(rows.schema_version, 1 | NATIVE_ANCESTRY_READ_SCHEMA)
            || rows.action_id != admission.action_id
            || rows.action_id
                != EntityId::derived("commit-admission-action-v1", position.as_bytes())
            || rows.input_digest != plan.input_digest(head)?
            || rows.source_ledger_id != rows.result_commit.ledger_id
            || admission.subject_id != head.agent_id
            || admission.branch_id != head.branch_id
            || admission.controller_epoch != head.controller_epoch
            || admission.software_generation != head.software_generation
            || admission.conflict_key != position
            || admission.expected_parent.is_some()
            || admission.expected_head_revision.is_some()
            || admission.operation_id != Some(plan.operation.operation_id)
            || admission.attempt_id != Some(plan.attempt.attempt_id)
            || !admission
                .conflict_aliases
                .contains(&crate::authority::task_revision_position(&plan.task))
        {
            return Err(invalid(
                "transition does not bind the original dispatch position",
            ));
        }
        self.original("subject_branch_heads", "agent_id", head.agent_id, head)?;
        self.original("tasks", "task_id", plan.task.task_id, &plan.task)?;
        self.original(
            "operations",
            "operation_id",
            plan.operation.operation_id,
            &plan.operation,
        )?;
        self.original(
            "attempts",
            "attempt_id",
            plan.attempt.attempt_id,
            &plan.attempt,
        )?;
        let task = plan.projection(rows.result_commit)?;
        if rows.updated.len() != 1
            || rows.updated[0].entity_id != task.task_id
            || rows.updated[0].record_revision != task.record_revision
        {
            return Err(invalid("updated entities differ from the dispatch task"));
        }
        let mut changed = 0;
        for table in &rows.tables {
            for change in &table.changes {
                if table.before.table.name != "tasks" {
                    return Err(invalid("dispatch wrote outside its original task"));
                }
                let before = change
                    .before
                    .as_ref()
                    .ok_or_else(|| invalid("dispatch cannot create a task"))?;
                if column(table, before, "task_id", invalid)? != &Cell::Text(task.task_id.to_string()) {
                    return Err(invalid("dispatch changed another task"));
                }
                let mut expected = table
                    .before
                    .table
                    .columns
                    .iter()
                    .cloned()
                    .zip(before.iter().cloned())
                    .collect::<BTreeMap<_, _>>();
                expected.insert("data".into(), Cell::Text(serde_json::to_string(&task)?));
                expected.insert(
                    "record_revision".into(),
                    Cell::Integer(i64::try_from(task.record_revision.0).map_err(invalid)?),
                );
                expected.insert("updated_commit_seq".into(), Cell::LocalSequence);
                let expected = table
                    .before
                    .table
                    .columns
                    .iter()
                    .map(|name| {
                        expected
                            .get(name)
                            .cloned()
                            .ok_or_else(|| invalid("unknown dispatch result column"))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                if change.after.as_ref() != Some(&expected) {
                    return Err(invalid("dispatch write differs from its named marker"));
                }
                changed += 1;
            }
        }
        if changed != 1 {
            return Err(invalid("missing or repeated dispatch task write"));
        }
        Ok(())
    }
}

impl Store {
    pub(crate) fn canonical_native_dispatch(
        &self,
        invocation: &TaskInvocation,
        operation: OperationRecord,
        attempt: AttemptRecord,
    ) -> Result<NativeDispatchTransition, ShenkoError> {
        use shenko_types::error::ControlPreparationRecord::{SubjectHead, Task};
        // 主体头、祖先和模型步骤的明确排序拒绝共用三次额外准备。
        let mut retries = 3;
        let mut target_revision = None;
        loop {
            let _phase = crate::timing::Phase::bound("native.dispatch_commit", crate::timing::Binding {
                task_id: Some(invocation.task_id), operation_id: Some(operation.operation_id),
                attempt_id: Some(attempt.attempt_id), ..Default::default()
            });
            let (head, mut position) = self.task_admission_position(invocation.task_id, String::new())?;
            let task = position.expected_tasks.first().ok_or_else(|| conflict("task missing"))?;
            // 授权源拒绝排序并不说明哪个前驱变了。重备不能跨过目标自己的修订。
            if *target_revision.get_or_insert(task.record_revision) != task.record_revision {
                return Err(conflict("dispatch target changed before re-preparation"));
            }
            let plan = DispatchPlan {
                invocation: invocation.clone(), task: task.clone(),
                operation: operation.clone(), attempt: attempt.clone(),
            };
            plan.validate(&head)
                .map_err(|error| conflict(format!("source precondition changed: {error}")))?;
            position.key = plan.position();
            position.operation_id = Some(operation.operation_id);
            position.attempt_id = Some(attempt.attempt_id);
            let expected = position.expected_tasks.clone();
            let (prepared, fresh) = match self.prepare_dispatch_transition(&head, plan, position) {
                Err(ShenkoError::ControlPreparationChanged { record, record_id, .. })
                    if retries > 0 && (matches!(record, SubjectHead)
                        || (matches!(record, Task) && record_id != invocation.task_id)) => {
                    retries -= 1;
                    continue;
                }
                result => result?,
            };
            let authority = if fresh && retries > 0
                && operation.operation_name == crate::external::MODEL_CHILD_STEP_OPERATION
            {
                // None 仅来自授权源明确拒绝并已清理准备。获选或 acquire 失败不得重试。
                let Some(authority) = self.order_sealed_admission(prepared.admission, expected, Vec::new())? else {
                    retries -= 1;
                    continue;
                };
                authority
            } else {
                self.reserve_sealed_admission(prepared.admission, expected, Vec::new())?
            };
            let mode = if fresh { DispatchApplyMode::Current } else { DispatchApplyMode::Prepared };
            match self.apply_dispatch_transition(&prepared.transition_ref, &authority, mode) {
                Err(ShenkoError::ControlPreparationChanged { record: Task, record_id, .. })
                    if fresh && authority.grant().is_none() && retries > 0 && record_id != invocation.task_id => retries -= 1,
                result => return result,
            }
        }
    }

    /// The boolean belongs to this live call, not to the durable plan or the
    /// provider grant. A crash/retry cannot recover it from `replayed=false`.
    fn prepare_dispatch_transition(
        &self,
        head: &SubjectBranchHead,
        plan: DispatchPlan,
        mut position: crate::authority::AdmissionPosition,
    ) -> Result<(PreparedTransition, bool), ShenkoError> {
        position.aliases.sort();
        position.aliases.dedup();
        position.reads.sort();
        position.reads.dedup();
        let action_id = EntityId::derived("commit-admission-action-v1", position.key.as_bytes());
        let _phase = crate::timing::Phase::bound("canonical.prepare", crate::timing::Binding {
            subject_id: Some(head.agent_id), task_id: Some(plan.task.task_id), action_id: Some(action_id),
            operation_id: Some(plan.operation.operation_id), attempt_id: Some(plan.attempt.attempt_id),
        });
        let input_digest = plan.input_digest(head)?;
        if let Some(prepared) = self.prepared_transition(action_id, &input_digest)? {
            return Ok((prepared, false));
        }
        let predecessor_ref =
            self.prepare_control_predecessor_for_admission(head, &position.expected_tasks, &[])?;
        let authority = self
            .reserve_authority()?
            .with_read_conditions(position.expected_tasks.clone(), Vec::new());
        authority.with_mutation(&self.ledger, || {
            let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
            let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
            authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
            if !self
                .native_invocation_current_tx(&tx, &plan.task, &plan.invocation)
                .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?
            {
                return Err(conflict("source invocation was fenced before preparation"));
            }
            if let Some(prepared) = crate::control_transition::prepared_transition_at(&tx, action_id, &input_digest)? {
                return Ok((prepared, false));
            }
            // Dispatcher ownership is local and was checked above. Only the
            // shared factual transaction below contributes to the read set.
            let (rows, ()) = self.capture_native_ancestry_transition(&tx, RowTransitionInput {
                action_id, input_digest: input_digest.clone(), head,
            }, &plan.read_selectors(head), |commit, _| self.evaluate_dispatch(&tx, head, &plan, commit))?;
            let transition = DispatchTransition { rows, plan: plan.clone() };
            let result_commit = transition.rows.result_commit;
            let bytes = serde_json::to_vec(&transition)?;
            if bytes.len() > MAX_IMAGE_BYTES { return Err(conflict("dispatch exceeds the 64 MiB admission budget")); }
            let ancestry = validate_native_ancestry(&transition.rows, &plan.task, false)?;
            let (transition_ref, payload_ref) = self.cas.seal_action(CODEC, 2, &bytes, |transition_ref| {
                let envelope = serde_json::json!({
                    "schema_version":1,"kind":"store.control_admission","head":head,
                    "source_ledger_id":self.ledger.ledger_id(),"predecessor_ref":predecessor_ref,
                    "expected_tasks":position.expected_tasks,"snapshot_tasks":position.snapshot_tasks,"expected_steps":[],
                    "action":{"kind":"native.dispatch","task_id":plan.task.task_id,"transition_ref":transition_ref},
                });
                validate_native_ancestry_envelope(&envelope, &ancestry)?;
                Ok(serde_json::to_vec(&envelope)?)
            })?;
            let admission = CommitAdmission {
                schema_version:1, subject_id:head.agent_id, branch_id:head.branch_id.clone(), action_id,
                conflict_key:position.key.clone(), conflict_aliases:position.aliases.clone(), required_unconsumed:position.reads.clone(),
                expected_parent:None, expected_head_revision:None, controller_epoch:head.controller_epoch,
                software_generation:head.software_generation.clone(), operation_id:position.operation_id,
                attempt_id:position.attempt_id, payload_ref,
            };
            transition.validate(&admission)?;
            tx.execute("INSERT INTO control_prepared_transitions(action_id,input_digest,admission,result_commit,transition_ref) VALUES(?1,?2,?3,?4,?5)",
                params![action_id.to_string(),input_digest.0,serde_json::to_string(&admission)?,serde_json::to_string(&result_commit)?,serde_json::to_string(&transition_ref)?])
                .map_err(storage_error)?;
            self.record_subject_commit(&tx, result_commit, 1)?;
            crate::timing::measure("sqlite.commit", || tx.commit()).map_err(storage_error)?;
            Ok((PreparedTransition { admission, transition_ref }, true))
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }

    fn evaluate_dispatch(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        plan: &DispatchPlan,
        commit: CommitRef,
    ) -> Result<(Vec<UpdatedEntity>, ()), ShenkoError> {
        let current = crate::store::read_subject_head(tx, head.agent_id)?;
        if !same(&current, head)? {
            return Err(crate::native_transition::head_moved(head, &current));
        }
        let task = crate::child::read_task(tx, plan.task.task_id)
            .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?
            .ok_or_else(|| conflict("task disappeared before dispatch"))?;
        if !same(&task, &plan.task)? {
            return Err(conflict("task changed before dispatch"));
        }
        crate::child::ensure_owner_active(tx, &task, head)
            .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?;
        Self::check_dispatch_originals(tx, plan)?;
        let task = plan.projection(commit)?;
        crate::child::write_task(tx, &task)
            .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?;
        Ok((
            vec![UpdatedEntity {
                entity_id: task.task_id,
                record_revision: task.record_revision,
            }],
            (),
        ))
    }

    fn check_dispatch_originals(tx: &Transaction<'_>, plan: &DispatchPlan) -> Result<(), ShenkoError> {
        for (sql, id, original) in [
            (
                "SELECT data FROM operations WHERE operation_id=?1",
                plan.operation.operation_id,
                serde_json::to_value(&plan.operation)?,
            ),
            (
                "SELECT data FROM attempts WHERE attempt_id=?1",
                plan.attempt.attempt_id,
                serde_json::to_value(&plan.attempt)?,
            ),
        ] {
            let stored: Option<String> = tx
                .query_row(sql, [id.to_string()], |row| row.get(0))
                .optional()
                .map_err(storage_error)?;
            if stored
                .map(|data| serde_json::from_str::<serde_json::Value>(&data))
                .transpose()?
                != Some(original)
            {
                return Err(conflict(
                    "original operation/attempt changed before dispatch",
                ));
            }
        }
        Ok(())
    }

    fn read_dispatch_transition(
        &self,
        reference: &ObjectRef,
    ) -> Result<DispatchTransition, ShenkoError> {
        if reference.codec.name != CODEC
            || !matches!(reference.codec.major, 1 | 2)
            || reference.media_type != "application/json"
            || reference.bytes > MAX_IMAGE_BYTES as u64
        {
            return Err(invalid("unsupported transition type or size"));
        }
        if reference.codec.major == 2 {
            crate::native_facts::typed_json(reference, CODEC, 2)?;
        }
        let bytes = self.cas.read_object(&reference.digest)?;
        if bytes.len() as u64 != reference.bytes || Digest::blake3(&bytes) != reference.digest {
            return Err(invalid("transition bytes differ"));
        }
        let transition: DispatchTransition = serde_json::from_slice(&bytes).map_err(invalid)?;
        if transition.rows.schema_version != if reference.codec.major == 2 { NATIVE_ANCESTRY_READ_SCHEMA } else { 1 } {
            return Err(invalid("dispatch reader version differs from its ancestry witness"));
        }
        self.verify_transition_objects(&transition.rows)?;
        Ok(transition)
    }

    pub(crate) fn apply_dispatch_transition(
        &self,
        reference: &ObjectRef,
        authority: &AuthorityReservation,
        mode: DispatchApplyMode,
    ) -> Result<NativeDispatchTransition, ShenkoError> {
        let admission = authority
            .admission()
            .ok_or_else(|| invalid("missing dispatch admission"))?;
        let _phase = crate::timing::Phase::bound("canonical.apply", crate::timing::Binding {
            subject_id: Some(admission.subject_id), action_id: Some(admission.action_id),
            operation_id: admission.operation_id, attempt_id: admission.attempt_id,
            ..Default::default()
        });
        let transition = self.read_dispatch_transition(reference)?;
        transition.validate(admission)?;
        let envelope: serde_json::Value =
            serde_json::from_slice(&self.cas.read_object(&admission.payload_ref.digest)?)?;
        if envelope["action"]
            != serde_json::json!({"kind":"native.dispatch","task_id":transition.plan.task.task_id,"transition_ref":reference})
            || envelope["head"] != serde_json::to_value(&transition.rows.original_head)?
            || envelope["source_ledger_id"]
                != serde_json::to_value(transition.rows.source_ledger_id)?
        {
            return Err(invalid(
                "dispatch action differs from its admitted envelope",
            ));
        }
        if transition.rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
            let ancestry = validate_native_ancestry(&transition.rows, &transition.plan.task, false)?;
            validate_native_ancestry_envelope(&envelope, &ancestry)?;
        }
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn)
                    .map_err(storage_error)?;
                if admission_materialized(&tx, admission)? {
                    crate::timing::measure("sqlite.commit", || tx.commit()).map_err(storage_error)?;
                    authority.materialized();
                    return Ok(NativeDispatchTransition::AlreadyCommitted);
                }
                match mode {
                    DispatchApplyMode::Learned => authority.check_materialization(&tx)?,
                    DispatchApplyMode::Prepared => authority.check(
                        &tx,
                        self.capabilities.incarnation,
                        Some(admission.subject_id),
                    )?,
                    DispatchApplyMode::Current => {
                        let plan = &transition.plan;
                        let local = authority.grant().is_none();
                        let checked = authority.check_read_set(
                            &tx, self.capabilities.incarnation, Some(admission.subject_id),
                            local.then_some(plan.task.task_id),
                        );
                        if transition.rows.source_ledger_id != self.ledger.ledger_id() {
                            return Err(invalid(
                                "fresh dispatch is not its original source ledger",
                            ));
                        }
                        if local && let Err(change @ ShenkoError::ControlPreparationChanged { .. }) = checked {
                            // 祖先在封存后推进。仅撤销本次未排序的准备，不动已选或历史派发。
                            if !self.native_invocation_current_tx(&tx, &plan.task, &plan.invocation)
                                .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?
                            {
                                return Err(conflict("dispatch invocation changed before local order"));
                            }
                            Self::check_dispatch_originals(&tx, plan)?;
                            let deleted = tx.execute(
                                "DELETE FROM control_prepared_transitions WHERE action_id=?1 AND admission=?2 AND transition_ref=?3",
                                params![admission.action_id.to_string(), serde_json::to_string(admission)?, serde_json::to_string(reference)?],
                            ).map_err(storage_error)?;
                            if deleted != 1 { return Err(conflict("local dispatch preparation changed")); }
                            crate::timing::measure("sqlite.commit", || tx.commit()).map_err(storage_error)?;
                            return Err(change);
                        }
                        checked?;
                        let task = crate::child::read_task(&tx, transition.plan.task.task_id)
                            .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?
                            .ok_or_else(|| conflict("current dispatch task disappeared"))?;
                        if !self
                            .native_invocation_current_tx(&tx, &task, &transition.plan.invocation)
                            .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?
                        {
                            return Ok(NativeDispatchTransition::Fenced);
                        }
                    }
                }
                if transition.rows.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
                    let (head, _) = crate::store::read_subject(&tx, admission.subject_id)?;
                    crate::child::ensure_owner_active(&tx, &transition.plan.task, &head)
                        .map_err(|error| source_error(error, NativeErrorDomain::Dispatch))?;
                }
                let local_commit =
                    CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
                transition.rows.apply_rows(&tx, local_commit.seq)?;
                authority.record_canonical_admission(
                    &tx,
                    local_commit,
                    transition.rows.result_commit,
                    reference,
                    transition.rows.created_at,
                )?;
                self.record_subject_commit(&tx, local_commit, 1)?;
                crate::timing::measure("sqlite.commit", || tx.commit()).map_err(storage_error)?;
                authority.materialized();
                Ok(
                    if matches!(mode, DispatchApplyMode::Current)
                        && authority.grant().is_none_or(|grant| !grant.replayed)
                    {
                        NativeDispatchTransition::Won
                    } else {
                        NativeDispatchTransition::AlreadyCommitted
                    },
                )
            },
            |error| matches!(error, ShenkoError::Storage(_)),
        )
    }

    pub(crate) fn recover_dispatch_transition(
        &self,
        grant: &CommitAuthorityGrant,
        reference: &ObjectRef,
    ) -> Result<NativeDispatchTransition, ShenkoError> {
        let authority = self.reserve_recovered_admission(grant.clone(), Vec::new(), Vec::new())?;
        self.apply_dispatch_transition(reference, &authority, DispatchApplyMode::Learned)
    }
}
