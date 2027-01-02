//! Typed dependency predicates for direct native arm and original-result T2.
//!
//! These selectors only change which exact rows form a witness. Capture and
//! every materialization query the same predicate, including its empty range;
//! no cache, SQL supplied by a sender, or fresh execution permission is used.
use super::{
    Cell, Image, MAX_CAPTURE_BYTES, ROW_CAPTURE_REFUSAL, Table, charge_image,
    invalid, json_size, key_with_budget, quoted, storage_error,
};
use rusqlite::{Connection, Row, params_from_iter, types::ValueRef};
use serde::{Deserialize, Serialize};
use shenko_types::{error::ShenkoError, ids::EntityId, operation::{AttemptRecord, OperationRecord},
    subject::SubjectBranchHead, task::{TaskOwner, TaskRecord}};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NativeAncestry {
    pub task_id: EntityId,
    pub agent_id: EntityId,
    pub root_task_id: EntityId,
}

impl NativeAncestry {
    pub(crate) fn new(task: &TaskRecord, head: &SubjectBranchHead) -> Self {
        Self { task_id: task.task_id, agent_id: head.agent_id, root_task_id: head.subject_root_task_id }
    }

    /// Follow the same bounded owner chain as the admission position. The
    /// branch predicate stops before the root, but the Node read fence also
    /// includes that root's complete original row. Only IDs survive each read.
    fn keys(&self, conn: &Connection, remaining: &mut usize) -> Result<AncestryKeys, ShenkoError> {
        let mut tasks = BTreeSet::new();
        let mut steps = BTreeSet::new();
        let mut parents = BTreeSet::new();
        let mut next = self.task_id;
        let mut is_parent = false;
        let mut branch_open = true;
        let mut statement = conn.prepare("SELECT data FROM main.tasks WHERE task_id=?1").map_err(storage_error)?;
        loop {
            let mut query = statement.query([next.to_string()]).map_err(storage_error)?;
            let row = query.next().map_err(storage_error)?
                .ok_or_else(|| ShenkoError::not_found("native ancestry task"))?;
            let ValueRef::Text(data) = row.get_ref(0).map_err(storage_error)? else {
                return Err(invalid("native ancestry task is not JSON text"));
            };
            if data.len() > *remaining { return Err(ShenkoError::conflict(ROW_CAPTURE_REFUSAL)); }
            let task: TaskRecord = serde_json::from_slice(data).map_err(invalid)?;
            if task.task_id != next || task.agent_id != self.agent_id || task.record_schema_version != 1 {
                return Err(invalid("native ancestry physical identity or subject differs"));
            }
            charge_image(remaining, 128)?;
            tasks.insert(next.to_string());
            if branch_open {
                if task.kind == "subject_root" { branch_open = false; }
                else {
                    if let Some(step) = task.created_by_step_id { steps.insert(step.to_string()); }
                    if !matches!(task.owner, TaskOwner::Task { id } if id != self.root_task_id) {
                        branch_open = false;
                    }
                }
            }
            if is_parent && next == self.root_task_id { break; }
            let TaskOwner::Task { id } = task.owner else { break; };
            if !parents.insert(id) || parents.len() > 64 {
                return Err(invalid("native ancestry owner cycle or depth exceeded"));
            }
            next = id;
            is_parent = true;
        }
        Ok(AncestryKeys { tasks, steps })
    }
}

struct AncestryKeys { tasks: BTreeSet<String>, steps: BTreeSet<String> }

fn selected_keys(column: &str, keys: &BTreeSet<String>) -> (String, Vec<String>) {
    if keys.is_empty() { return ("0".into(), Vec::new()); }
    let parameters = keys.iter().cloned().collect::<Vec<_>>();
    let placeholders = (1..=parameters.len()).map(|index| format!("?{index}"))
        .collect::<Vec<_>>().join(",");
    (format!("{} IN ({placeholders})", quoted(column)), parameters)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum NativeReadSelector {
    ArmOperation { operation_id: EntityId, task_id: EntityId, logical_key: String },
    ArmAttempt { attempt_id: EntityId, operation_id: EntityId },
    OriginalOperation { operation_id: EntityId },
    OriginalAttempt { attempt_id: EntityId },
    OriginalReceipt { receipt_id: EntityId },
    ArmPublication { task_id: EntityId },
    DirectCompletionHead { agent_id: EntityId },
    TaskAncestry { ancestry: NativeAncestry, ordinary_children: bool },
    AuthoringSteps { ancestry: NativeAncestry },
}

impl NativeReadSelector {
    pub(crate) fn table_name(&self) -> &'static str {
        match self {
            Self::ArmOperation { .. } | Self::OriginalOperation { .. } => "operations",
            Self::ArmAttempt { .. } | Self::OriginalAttempt { .. } => "attempts",
            Self::OriginalReceipt { .. } => "evidence_receipts",
            Self::ArmPublication { .. } => "subject_intents",
            Self::DirectCompletionHead { .. } => "subject_branch_heads",
            Self::TaskAncestry { .. } => "tasks",
            Self::AuthoringSteps { .. } => "subject_steps",
        }
    }

    fn matches_row(&self, row: &Row<'_>, table: &Table, remaining: usize,
        ancestry_keys: Option<&AncestryKeys>) -> Result<bool, ShenkoError> {
        if !matches!(self, Self::ArmOperation { .. } | Self::ArmAttempt { .. }
            | Self::TaskAncestry { ordinary_children: true, .. }) {
            return Ok(true);
        }
        let cell = |name: &str| -> Result<ValueRef<'_>, ShenkoError> {
            let index = table.columns.iter().position(|column| column == name)
                .ok_or_else(|| invalid("native predicate column is missing"))?;
            row.get_ref(index).map_err(storage_error)
        };
        let ValueRef::Text(data) = cell("data")? else {
            return Err(invalid("native predicate original is not JSON text"));
        };
        if data.len() > remaining {
            return Err(ShenkoError::conflict(ROW_CAPTURE_REFUSAL));
        }
        // The old absence validator compares deserialized EntityId values,
        // not JSON spellings. Stream and parse one bounded original at a time:
        // UUID aliases (case, simple, braced or URN form) cannot hide a match.
        // SQL candidate prefilter seeks indexes (json_valid-guarded); this check stays exact.
        match self {
            Self::ArmOperation { operation_id, task_id, logical_key } => {
                let original: OperationRecord = serde_json::from_slice(data).map_err(invalid)?;
                Ok(cell("operation_id")? == ValueRef::Text(operation_id.to_string().as_bytes())
                    || original.operation_id == *operation_id
                    || (original.task_id == *task_id && original.logical_key == *logical_key))
            }
            Self::ArmAttempt { attempt_id, operation_id } => {
                let original: AttemptRecord = serde_json::from_slice(data).map_err(invalid)?;
                Ok(cell("attempt_id")? == ValueRef::Text(attempt_id.to_string().as_bytes())
                    || original.attempt_id == *attempt_id
                    || cell("operation_id")? == ValueRef::Text(operation_id.to_string().as_bytes())
                    || original.operation_id == *operation_id)
            }
            Self::TaskAncestry { ancestry, ordinary_children: true } => {
                let original: TaskRecord = serde_json::from_slice(data).map_err(invalid)?;
                let ValueRef::Text(key) = cell("task_id")? else {
                    return Err(invalid("native task scope has a non-text primary key"));
                };
                let key = std::str::from_utf8(key).map_err(invalid)?;
                let keys = ancestry_keys.ok_or_else(|| invalid("native task scope lacks its ancestry"))?;
                Ok(keys.tasks.contains(key)
                    || (!original.background && original.owner == (TaskOwner::Task { id: ancestry.task_id })))
            }
            _ => Ok(true),
        }
    }

    pub(super) fn image(&self, conn: &Connection, table: &Table, remaining: &mut usize) -> Result<Image, ShenkoError> {
        if table.name != self.table_name() {
            return Err(invalid("native selector/table mismatch"));
        }
        let ancestry_keys = match self {
            Self::TaskAncestry { ancestry, .. } | Self::AuthoringSteps { ancestry } => Some(ancestry.keys(conn, remaining)?),
            _ => None,
        };
        let (key_column, condition, parameters): (&str, String, Vec<String>) = match self {
            Self::ArmOperation { operation_id, task_id, logical_key } => ("operation_id", "rowid IN (SELECT rowid FROM main.operations WHERE operation_id=?1 UNION SELECT rowid FROM main.operations WHERE CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.operation_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END=?2 UNION SELECT rowid FROM main.operations WHERE CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.task_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END=?3 AND CASE WHEN json_valid(data) THEN json_extract(data,'$.logical_key') END=?4)".into(), vec![operation_id.to_string(), operation_id.to_string().replace('-', ""), task_id.to_string().replace('-', ""), logical_key.clone()]),
            Self::ArmAttempt { attempt_id, operation_id } => ("attempt_id", "rowid IN (SELECT rowid FROM main.attempts WHERE attempt_id=?1 UNION SELECT rowid FROM main.attempts WHERE CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.attempt_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END=?2 UNION SELECT rowid FROM main.attempts WHERE operation_id=?3 UNION SELECT rowid FROM main.attempts WHERE CASE WHEN json_valid(data) THEN replace(replace(replace(replace(lower(json_extract(data,'$.operation_id')),'urn:uuid:',''),'-',''),'{',''),'}','') END=?4)".into(), vec![attempt_id.to_string(), attempt_id.to_string().replace('-', ""), operation_id.to_string(), operation_id.to_string().replace('-', "")]),
            Self::OriginalOperation { operation_id } => ("operation_id", "operation_id=?1".into(), vec![operation_id.to_string()]),
            Self::OriginalAttempt { attempt_id } => ("attempt_id", "attempt_id=?1".into(), vec![attempt_id.to_string()]),
            Self::OriginalReceipt { receipt_id } => ("receipt_id", "receipt_id=?1".into(), vec![receipt_id.to_string()]),
            Self::ArmPublication { task_id } => ("intent_id", "intent_id=?1 AND kind='publication'".into(), vec![task_id.to_string()]),
            Self::DirectCompletionHead { agent_id } => ("agent_id", "agent_id=?1".into(), vec![agent_id.to_string()]),
            Self::TaskAncestry { ordinary_children: true, .. } => ("task_id", "1".into(), vec![]),
            Self::TaskAncestry { ordinary_children: false, .. } => {
                let keys = ancestry_keys.as_ref().ok_or_else(|| invalid("missing native ancestry keys"))?;
                let (condition, parameters) = selected_keys("task_id", &keys.tasks);
                ("task_id", condition, parameters)
            }
            Self::AuthoringSteps { .. } => {
                let keys = ancestry_keys.as_ref().ok_or_else(|| invalid("missing native authoring keys"))?;
                let (condition, parameters) = selected_keys("step_id", &keys.steps);
                ("step_id", condition, parameters)
            }
        };
        let key_index = table.columns.iter().position(|name| name == key_column)
            .ok_or_else(|| invalid("native selector is missing its primary key"))?;
        if table.key != [key_index] {
            return Err(invalid("native selector requires its original single-column primary key"));
        }
        let table_bytes = json_size(table, *remaining, ROW_CAPTURE_REFUSAL)?;
        charge_image(remaining, table_bytes)?;
        let columns = table.columns.iter().map(|column| quoted(column)).collect::<Vec<_>>().join(",");
        let mut statement = conn.prepare(&format!("SELECT {columns} FROM main.{} WHERE {condition}", quoted(&table.name)))
            .map_err(storage_error)?;
        let mut query = statement.query(params_from_iter(parameters)).map_err(storage_error)?;
        let mut rows = BTreeMap::new();
        while let Some(row) = query.next().map_err(storage_error)? {
            if !self.matches_row(row, table, *remaining, ancestry_keys.as_ref())? { continue; }
            charge_image(remaining, 128)?;
            let cells = table.columns.len().checked_mul(std::mem::size_of::<Cell>())
                .ok_or_else(|| ShenkoError::conflict(ROW_CAPTURE_REFUSAL))?;
            charge_image(remaining, cells)?;
            let mut values = Vec::with_capacity(table.columns.len());
            for index in 0..table.columns.len() {
                if table.local_sequence == Some(index) { values.push(Cell::LocalSequence); }
                else {
                    let value = row.get_ref(index).map_err(storage_error)?;
                    charge_image(remaining, match value { ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len(), _ => 0 })?;
                    values.push(Cell::read(value)?);
                }
            }
            let key = key_with_budget(table, &values, remaining)?;
            if rows.insert(key, values).is_some() {
                return Err(invalid("native predicate returned duplicate primary keys"));
            }
        }
        Ok(Image { table: table.clone(), rows })
    }

    pub(super) fn current_image(&self, conn: &Connection, table: &Table) -> Result<Image, ShenkoError> {
        let mut remaining = MAX_CAPTURE_BYTES;
        self.image(conn, table, &mut remaining)
    }
}

#[cfg(test)]
mod native_seek_tests {
    use super::*;
    struct TempDir(std::path::PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }
    fn new_dir(tag: &str) -> TempDir {
        let d = std::env::temp_dir().join(format!("shenko-seek-{tag}-{}", EntityId::new()));
        std::fs::create_dir_all(&d).unwrap();
        TempDir(d)
    }
    use crate::Store;
    use rusqlite::{Connection, params};
    use std::collections::BTreeMap;
    use shenko_types::{
        commit::CommitRef,
        ids::{BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision},
        object::{ArtifactRef, SchemaRef, VersionRef},
        operation::{
            AttemptDispatchStage, AttemptRecord, AuthorityRef, EffectStatus, OperationContractRef,
            OperationRecord, OperationState,
        },
        store::WriteBatch,
        subject::{
            GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
        },
        task::{DispatchEligibility, ImplementationRef, TaskInvocation, TaskOwner, TaskRecord, TaskState},
    };

    fn seek_store(tag: &str) -> (TempDir, Store, SubjectBranchHead) {
    let dir = new_dir(tag);
    let store = Store::open(dir.0.join("shenko.db"), dir.0.join("cas")).unwrap();
    let agent = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq::ZERO);
    let obj = store.cas.seal_object(b"seed", "text/plain", "test", "raw", 1).unwrap().object;
    let first_id = EntityId::new();
    let genesis = SubjectGenesis {
            genesis_id: EntityId::new(),
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: obj.clone(),
            initial_profile_ref: obj.clone(),
            home_manifest_ref: obj.clone(),
            bootstrap_event_ref: obj.clone(),
            created_commit: precommit,
        };
    let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("fixture-gen".into()),
            genesis_ref: GenesisRef {
                ledger_id,
                genesis_id: genesis.genesis_id,
            },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: precommit,
            next_step_id: first_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
    let first = SubjectStep {
            step_id: first_id,
            branch_id: head.branch_id.clone(),
            step_no: 1,
            expected_parent_commit: precommit,
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            state: SubjectStepState::Planned,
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
        };
    let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, obj, precommit);
    store.initialize_genesis(&genesis, &head, &first, &root_task).unwrap();
    store.start_subject_dispatcher().unwrap();
    (dir, store, head)
}

    fn seek_op_att(store: &Store, head: &SubjectBranchHead, seq: usize) -> (TaskInvocation, OperationRecord, AttemptRecord) {
    let kind = "bash";
    let payload = format!("cmd-{seq}");
    let input_ref = store.cas.seal_object(payload.as_bytes(), "application/json", "test", "input", 1).unwrap().object;
    let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq(1000 + seq as u64));
    let task = TaskRecord {
                record_schema_version: 1,
                task_id: EntityId::new(),
                task_revision: TaskRevision(1),
                record_revision: RecordRevision(1),
                agent_id: head.agent_id,
                conversation_id: head.agent_id,
                owner: TaskOwner::Conversation { id: head.agent_id },
                background: false,
                kind: kind.into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: head.agent_id,
                    artifact_digest: input_ref.digest.clone(),
                    registry_revision: 1,
                },
                input_ref: input_ref.clone(),
                state: TaskState::Pending { checkpoint_ref: None },
                abort_request: None,
                memos: serde_json::Map::from_iter([
                    (crate::child::NATIVE_CHILD.into(), serde_json::json!(true)),
                    (crate::child::NATIVE_INPUT.into(), serde_json::json!("object")),
                ]),
                residual_case_ids: vec![],
                created_by_step_id: None,
                dispatch_eligibility: DispatchEligibility::Ready,
                no_progress_crashes: 0,
                first_run_at: None,
                terminal_at: None,
                created_commit: commit,
                updated_commit: commit,
            };
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task.clone());
    store.commit(batch).unwrap();
    let claim = store.claim_native_task(task.task_id, task.implementation_ref.clone(), false).unwrap().expect("claim");
    let version_ref = VersionRef {
        artifact: ArtifactRef { digest: input_ref.digest.clone(), locator: "cas://fixture".into() },
        symbol: kind.into(),
        schema: SchemaRef { name: kind.into(), major: 1, digest: input_ref.digest.clone() },
    };
    let mut op = OperationRecord {
                record_schema_version: 1,
                operation_id: claim.operation_id,
                record_revision: RecordRevision(0),
                task_id: claim.task.task_id,
                logical_key: format!("{kind}/case"),
                operation_name: kind.into(),
                input_schema_version: 1,
                output_schema_version: 1,
                final_input_ref: input_ref.clone(),
                input_digest: input_ref.digest.clone(),
                contract_ref: OperationContractRef {
                    plugin_id: head.agent_id,
                    artifact_digest: input_ref.digest.clone(),
                    contract_digest: input_ref.digest.clone(),
                    receipt_reader_ref: version_ref.clone(),
                },
                resource_bindings_ref: input_ref.clone(),
                authority_ref: AuthorityRef {
                    delegation_id: claim.task.task_id,
                    delegation_revision: RecordRevision(1),
                    decision_ref: EntityId::new(),
                },
                acceptance_predicate_ref: input_ref.clone(),
                retry_contract_ref: input_ref.clone(),
                checkpoint_scope_ref: None,
                state: OperationState::InFlight,
                outcome: None,
                outcome_conflict: false,
                effect_status: EffectStatus::Unknown,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: commit,
                evidence_through: None,
            };
    op.logical_key = format!("{kind}/logical-{seq}");
    let mut attempt = AttemptRecord {
                record_schema_version: 1,
                attempt_id: EntityId::new(),
                operation_id: claim.operation_id,
                attempt_no: 1,
                invocation_id: claim.invocation.invocation_id,
                worker_id: claim.invocation.worker_id,
                node_id: claim.invocation.node_id,
                epoch: claim.invocation.epoch,
                implementation_ref: version_ref,
                dispatch_stage: AttemptDispatchStage::Armed,
                armed_commit: commit,
                provider_handle: None,
                provider_idempotency: None,
                transport_ref: None,
                started_at: Some(chrono::Utc::now()),
                last_observed_at: Some(chrono::Utc::now()),
                final_receipt_id: None,
            };
    attempt.operation_id = op.operation_id;
    (claim.invocation, op, attempt)
}

    fn oracle_image(
        conn: &Connection,
        table: &Table,
        selector: &NativeReadSelector,
        expect_count: usize,
    ) -> anyhow::Result<Image> {
        let cols = table.columns.iter().map(|c| quoted(c)).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT {cols} FROM main.{}", quoted(&table.name));
        let mut stmt = conn.prepare(&sql)?;
        let mut q = stmt.query([])?;
        let mut rows = BTreeMap::new();
        let mut budget = MAX_CAPTURE_BYTES;
        while let Some(row) = q.next()? {
            if !selector.matches_row(row, table, budget, None)? {
                continue;
            }
            let mut vals = Vec::with_capacity(table.columns.len());
            for i in 0..table.columns.len() {
                if table.local_sequence == Some(i) {
                    vals.push(Cell::LocalSequence);
                } else {
                    vals.push(Cell::read(row.get_ref(i)?)?);
                }
            }
            let k = key_with_budget(table, &vals, &mut budget)?;
            rows.insert(k, vals);
        }
        assert_eq!(rows.len(), expect_count, "selector oracle count mismatch");
        Ok(Image { table: table.clone(), rows })
    }

    fn insert_op(conn: &Connection, phys: &str, json: &str) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO operations(operation_id,record_revision,data,updated_commit_seq,created_at)
             VALUES(?1,0,?2,1,datetime('now'))",
            params![phys, json],
        )?;
        Ok(())
    }

    fn insert_att(conn: &Connection, phys_att: &str, phys_op: &str, json: &str) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq,created_at)
             VALUES(?1,?2,?3,1,datetime('now'))",
            params![phys_att, phys_op, json],
        )?;
        Ok(())
    }

    fn spellings(id: EntityId) -> [String; 5] {
        let s = id.to_string();
        [s.clone(), s.to_uppercase(), s.replace('-', ""), format!("{{{s}}}"), format!("urn:uuid:{s}")]
    }

    fn with_budget<T>(conn: &Connection, f: impl FnOnce(&Connection) -> anyhow::Result<T>) -> anyhow::Result<T> {
        conn.progress_handler(20_000, Some(|| true));
        let out = f(conn);
        conn.progress_handler(0, None::<fn() -> bool>);
        out
    }

    #[test]
    fn arm_operation_selector_seeks_with_exact_uuid_alias_parity() -> anyhow::Result<()> {
        let (_dir, store, head) = seek_store("op-seek");
        let (_, tpl_op, _) = seek_op_att(&store, &head, 1);
        let base = serde_json::to_string(&tpl_op)?;
        let tpl_oid = tpl_op.operation_id.to_string();
        let tpl_tid = tpl_op.task_id.to_string();

        let target_op = EntityId::new();
        let target_task = EntityId::new();
        let target_lk = "native/seek-op-target-lk".to_string();
        let unrelated = EntityId::new().to_string();

        {
            let conn = store.ledger.conn.lock();
            {
                let tx = conn.unchecked_transaction()?;
                for i in 0..4096usize {
                    let oid = EntityId::derived("op-fill", format!("{i}").as_bytes()).to_string();
                    let tid = EntityId::derived("task-fill", format!("{i}").as_bytes()).to_string();
                    let j = base
                        .replace(&tpl_oid, &oid)
                        .replace(&tpl_tid, &tid)
                        .replace(&tpl_op.logical_key, &format!("fill/{i}"));
                    insert_op(&tx, &oid, &j)?;
                }
                tx.commit()?;
            }

            // Physical PK branch: canonical target_op as physical PK, unrelated JSON fields.
            let mut phys_row: serde_json::Value = serde_json::from_str(&base)?;
            phys_row["operation_id"] = serde_json::json!(unrelated);
            phys_row["task_id"] = serde_json::json!(unrelated);
            phys_row["logical_key"] = serde_json::json!("unrelated");
            insert_op(&conn, &target_op.to_string(), &phys_row.to_string())?;

            // JSON operation_id branch: all 5 UUID spellings under non-matching physical PKs.
            for sp in spellings(target_op) {
                let mut v: serde_json::Value = serde_json::from_str(&base)?;
                v["operation_id"] = serde_json::json!(sp);
                v["task_id"] = serde_json::json!(unrelated);
                v["logical_key"] = serde_json::json!("unrelated");
                insert_op(&conn, &EntityId::new().to_string(), &v.to_string())?;
            }
            // (task_id, logical_key) branch: all 5 UUID spellings of task_id, matching logical_key.
            for sp in spellings(target_task) {
                let mut v: serde_json::Value = serde_json::from_str(&base)?;
                v["operation_id"] = serde_json::json!(EntityId::new().to_string());
                v["task_id"] = serde_json::json!(sp);
                v["logical_key"] = serde_json::json!(target_lk);
                insert_op(&conn, &EntityId::new().to_string(), &v.to_string())?;
            }
            // Negative controls: wrong logical_key or wrong task_id must stay unmatched.
            let mut neg1: serde_json::Value = serde_json::from_str(&base)?;
            neg1["operation_id"] = serde_json::json!(EntityId::new().to_string());
            neg1["task_id"] = serde_json::json!(target_task.to_string().to_uppercase());
            neg1["logical_key"] = serde_json::json!("wrong/lk");
            insert_op(&conn, &EntityId::new().to_string(), &neg1.to_string())?;

            let selector = NativeReadSelector::ArmOperation {
                operation_id: target_op,
                task_id: target_task,
                logical_key: target_lk,
            };
            let mut tables = super::super::layouts(&conn)?;
            let table = tables.remove("operations").unwrap();
            // 1 physical PK match + 5 operation_id aliases + 5 task_id/logical_key aliases = 11.
            let expected = oracle_image(&conn, &table, &selector, 11)?;
            let got = with_budget(&conn, |c| {
                let mut rem = MAX_CAPTURE_BYTES;
                selector.image(c, &table, &mut rem).map_err(Into::into)
            })
            .expect("ArmOperation selector must seek indexed candidates within 20000 VM steps");
            assert_eq!(got, expected, "ArmOperation Image must match exact predicate oracle");
        }
        Ok(())
    }

    #[test]
    fn arm_attempt_selector_seeks_and_local_seeks_preserve_layouts() -> anyhow::Result<()> {
        let (_dir, store, head) = seek_store("att-seek");
        let (_, tpl_op, tpl_att) = seek_op_att(&store, &head, 1);
        let abase = serde_json::to_string(&tpl_att)?;
        let tpl_aid = tpl_att.attempt_id.to_string();
        let tpl_oid = tpl_op.operation_id.to_string();

        let target_att = EntityId::new();
        let target_op = EntityId::new();
        let unrelated = EntityId::new().to_string();

        {
            let conn = store.ledger.conn.lock();
            {
                let tx = conn.unchecked_transaction()?;
                for i in 0..4096usize {
                    let aid = EntityId::derived("att-fill", format!("{i}").as_bytes()).to_string();
                    let oid = EntityId::derived("aop-fill", format!("{i}").as_bytes()).to_string();
                    let j = abase.replace(&tpl_aid, &aid).replace(&tpl_oid, &oid);
                    insert_att(&tx, &aid, &oid, &j)?;
                }
                tx.commit()?;
            }

            // 1) Physical attempt_id canonical match, unrelated JSON attempt_id / operation_id.
            let mut v: serde_json::Value = serde_json::from_str(&abase)?;
            v["attempt_id"] = serde_json::json!(unrelated);
            v["operation_id"] = serde_json::json!(unrelated);
            insert_att(&conn, &target_att.to_string(), &unrelated, &v.to_string())?;

            // 2) Five JSON attempt_id UUID spellings, unrelated physical IDs.
            for sp in spellings(target_att) {
                let mut v: serde_json::Value = serde_json::from_str(&abase)?;
                v["attempt_id"] = serde_json::json!(sp);
                v["operation_id"] = serde_json::json!(EntityId::new().to_string());
                insert_att(&conn, &EntityId::new().to_string(), &unrelated, &v.to_string())?;
            }
            // 3) Physical operation_id column == canonical target_op, JSON unrelated.
            let mut v: serde_json::Value = serde_json::from_str(&abase)?;
            v["attempt_id"] = serde_json::json!(EntityId::new().to_string());
            v["operation_id"] = serde_json::json!(EntityId::new().to_string());
            insert_att(&conn, &EntityId::new().to_string(), &target_op.to_string(), &v.to_string())?;

            // 4) JSON data.operation_id alias match with unrelated physical attempt_id and column operation_id.
            for sp in spellings(target_op) {
                let mut v: serde_json::Value = serde_json::from_str(&abase)?;
                v["attempt_id"] = serde_json::json!(EntityId::new().to_string());
                v["operation_id"] = serde_json::json!(sp);
                insert_att(&conn, &EntityId::new().to_string(), &EntityId::new().to_string(), &v.to_string())?;
            }

            let selector = NativeReadSelector::ArmAttempt {
                attempt_id: target_att,
                operation_id: target_op,
            };
            let layouts_before = super::super::layouts(&conn)?;
            let mut tables = layouts_before.clone();
            let table = tables.remove("attempts").unwrap();
            // 1 physical att + 5 JSON att spellings + 1 physical op + 5 JSON op spellings = 12.
            let expected = oracle_image(&conn, &table, &selector, 12)?;
            let got = with_budget(&conn, |c| {
                let mut rem = MAX_CAPTURE_BYTES;
                selector.image(c, &table, &mut rem).map_err(Into::into)
            })
            .expect("ArmAttempt selector must seek indexed candidates within 20000 VM steps");
            assert_eq!(got, expected, "ArmAttempt Image must match exact predicate oracle");

            // Local UUID indexes are excluded from frozen Table layouts across migrations.
            conn.execute_batch(
                "DROP INDEX operations_uuid_op_hex;
                 DROP INDEX operations_task_hex_key;
                 DROP INDEX attempts_uuid_att_hex;
                 DROP INDEX attempts_uuid_op_hex;",
            )?;
            crate::migrations::run_migrations(&conn)?;
            let layouts_after = super::super::layouts(&conn)?;
            assert_eq!(layouts_before["operations"], layouts_after["operations"]);
            assert_eq!(layouts_before["attempts"], layouts_after["attempts"]);
        }
        Ok(())
    }



    #[test]
    fn local_seeks_tolerate_non_json_attempt_data_on_migration() -> anyhow::Result<()> {
        let (_dir, store, _head) = seek_store("guard-non-json-mig");
        let (_, _, tpl_att) = seek_op_att(&store, &_head, 1);
        let conn = store.ledger.conn.lock();
        conn.execute_batch(
            "DROP INDEX operations_uuid_op_hex;
             DROP INDEX operations_task_hex_key;
             DROP INDEX attempts_uuid_att_hex;
             DROP INDEX attempts_uuid_op_hex;")?;
        // `attempts.data` is `TEXT NOT NULL` with no json_valid CHECK or json_extract trigger.
        conn.execute(
            "INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES('legacy-att-partial','legacy-op-1','{\"note\":\"legacy partial\"}',1)", [])?;
        conn.execute(
            "INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES('legacy-att-badjson','legacy-op-2','not-json',1)", [])?;
        conn.execute(
            "INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES('legacy-att-arr','legacy-op-3','[1,2]',1)", [])?;

        let target_att = EntityId::new();
        let target_op = EntityId::new();
        let mut av: serde_json::Value = serde_json::from_str(&serde_json::to_string(&tpl_att)?)?;
        av["attempt_id"] = serde_json::json!(format!("{{{}}}", target_att));
        av["operation_id"] = serde_json::json!(EntityId::new());
        let good_att_id = EntityId::new().to_string();
        conn.execute("INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES(?1,?2,?3,1)",
            params![good_att_id, EntityId::new().to_string(), av.to_string()])?;

        let layouts_before = super::super::layouts(&conn)?;
        crate::migrations::run_migrations(&conn)?;
        let layouts_after = super::super::layouts(&conn)?;
        assert_eq!(layouts_before["operations"], layouts_after["operations"]);
        assert_eq!(layouts_before["attempts"], layouts_after["attempts"]);

        let mut tables = layouts_after.clone();
        let att_table = tables.remove("attempts")
            .ok_or_else(|| anyhow::anyhow!("missing attempts layout"))?;
        let selector = NativeReadSelector::ArmAttempt { attempt_id: target_att, operation_id: target_op };
        let got = with_budget(&conn, |c| {
            let mut rem = MAX_CAPTURE_BYTES;
            selector.image(c, &att_table, &mut rem).map_err(Into::into)
        })?;
        assert_eq!(got.rows.len(), 1, "braced JSON attempt_id alias must still be found on dirty DB");

        // Non-JSON write permitted by DDL still succeeds after index creation, and clean targets ignore it:
        conn.execute("INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES('post-att-badjson','post-op','broken',1)", [])?;
        let clean_sel = NativeReadSelector::ArmAttempt { attempt_id: EntityId::new(), operation_id: EntityId::new() };
        let mut rem_c = MAX_CAPTURE_BYTES;
        assert_eq!(clean_sel.image(&conn, &att_table, &mut rem_c)?.rows.len(), 0);

        // A non-JSON row whose physical attempt_id equals target_att is still surfaced by physical branch and fails closed:
        let pk_target = EntityId::new();
        conn.execute("INSERT INTO attempts(attempt_id,operation_id,data,updated_commit_seq) VALUES(?1,'op', 'still-not-json', 1)", params![pk_target.to_string()])?;
        let pk_sel = NativeReadSelector::ArmAttempt { attempt_id: pk_target, operation_id: EntityId::new() };
        let mut rem_pk = MAX_CAPTURE_BYTES;
        assert!(pk_sel.image(&conn, &att_table, &mut rem_pk).is_err());
        Ok(())
    }

}
