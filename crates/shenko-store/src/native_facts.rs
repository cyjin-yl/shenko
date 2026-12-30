//! Local application proofs and exact source reads for the direct native chain.
//!
//! A copied applied event is not this installation's materialization. The
//! physical receipt can belong to an earlier writer of the same installation;
//! it never transfers that writer's execution permission.
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    authority::CommitAdmission,
    commit::CommitRef,
    error::ShenkoError,
    ids::EntityId,
    object::{Digest, ObjectRef},
    subject::SubjectStep,
    task::{TaskOwner, TaskRecord},
};

use crate::{
    Store,
    authority::{admission_applied, task_revision_position},
    control_transition::{Cell, MAX_IMAGE_BYTES, NATIVE_DIRECT_COMPLETION_READ_SCHEMA, NATIVE_OPERATION_READ_SCHEMA,
        NATIVE_SUBJECT_READ_SCHEMA, RowTransition, TableTransition},
    store::storage_error,
};

#[path = "native_ancestry.rs"]
mod ancestry;
pub(crate) use ancestry::{validate_native_ancestry, validate_native_ancestry_envelope,
    validate_native_ancestry_fences};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CanonicalFact {
    pub admission: CommitAdmission,
    pub transition_ref: ObjectRef,
}

pub(crate) fn invalid(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::other(format!("invalid direct native fact: {reason}"))
}

pub(crate) fn conflict(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::conflict(format!("direct native fact: {reason}"))
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum NativeErrorDomain {
    Arm,
    Claim,
    Dispatch,
    T2,
}

impl NativeErrorDomain {
    fn conflict_prefix(self) -> &'static str {
        match self {
            Self::Arm => "canonical native arm",
            Self::Claim => "canonical native claim",
            Self::Dispatch => "canonical native dispatch",
            Self::T2 => "canonical native T2",
        }
    }
}

pub(crate) fn source_error(error: anyhow::Error, domain: NativeErrorDomain) -> ShenkoError {
    match error.downcast::<ShenkoError>() {
        Ok(error) => error,
        Err(error) if error.is::<rusqlite::Error>() || error.is::<serde_json::Error>() => {
            storage_error(error)
        }
        Err(error) => ShenkoError::conflict(format!("{}: {error}", domain.conflict_prefix())),
    }
}

pub(crate) fn same(left: &impl Serialize, right: &impl Serialize) -> Result<bool, ShenkoError> {
    Ok(serde_json::to_value(left)? == serde_json::to_value(right)?)
}

pub(crate) fn typed_json(
    reference: &ObjectRef,
    codec: &str,
    major: u32,
) -> Result<(), ShenkoError> {
    if reference.codec.name != codec
        || reference.codec.major != major
        || reference.codec.digest != Digest::blake3(codec.as_bytes())
        || reference.store_namespace != "commit-authority"
        || reference.media_type != "application/json"
        || reference.bytes > MAX_IMAGE_BYTES as u64
    {
        return Err(invalid("unsupported typed object or size"));
    }
    Ok(())
}

pub(crate) fn column<'a, F>(
    table: &TableTransition,
    row: &'a [Cell],
    name: &str,
    invalid_error: F,
) -> Result<&'a Cell, ShenkoError>
where
    F: FnOnce(String) -> ShenkoError,
{
    table
        .before
        .table
        .columns
        .iter()
        .position(|column| column == name)
        .and_then(|index| row.get(index))
        .ok_or_else(|| invalid_error(format!("missing {}.{name}", table.before.table.name)))
}

/// A v3 direct native transition depends on the immutable authoring step,
/// not every step's mutable S0 fields. Its full creator comes from the verified
/// S1/claim/E1 chain. The row engine separately rechecks read_subject's current
/// successor predicate at materialization; this is not an absence witness.
pub(crate) fn validate_subject_read(
    rows: &RowTransition,
    creator: &SubjectStep,
) -> Result<(), ShenkoError> {
    if !matches!(rows.schema_version, NATIVE_SUBJECT_READ_SCHEMA | NATIVE_OPERATION_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA) {
        return Ok(());
    }
    let tables = rows.tables.iter()
        .filter(|table| table.before.table.name == "subject_steps").collect::<Vec<_>>();
    let [table] = tables.as_slice() else {
        return Err(invalid("missing unique direct native creator witness"));
    };
    if table.complete_read || table.read_range.is_some() || !table.changes.is_empty()
        || table.before.rows.len() != 1 || creator.step_id == rows.original_head.next_step_id
    {
        return Err(invalid("direct native subject read must name only its creator"));
    }
    let row = table.before.rows.values().next()
        .ok_or_else(|| invalid("missing direct native creator row"))?;
    let Cell::Text(data) = column(table, row, "data", invalid)? else {
        return Err(invalid("direct native creator is not JSON"));
    };
    if column(table, row, "step_id", invalid)? != &Cell::Text(creator.step_id.to_string())
        || serde_json::from_str::<serde_json::Value>(data).map_err(invalid)?
            != serde_json::to_value(creator)?
    {
        return Err(invalid("direct native creator differs from its original proof"));
    }
    Ok(())
}

/// This is usable only after the caller independently proves the action's
/// direct-root ancestry and, for completion, its ordinary-child absence.
pub(crate) fn narrow_task_read(
    rows: &mut RowTransition,
    task: &TaskRecord,
) -> Result<(), ShenkoError> {
    let table = rows
        .tables
        .iter_mut()
        .find(|table| table.before.table.name == "tasks")
        .ok_or_else(|| invalid("missing native task read"))?;
    let [change] = table.changes.as_slice() else {
        return Err(invalid("direct action must change exactly its task"));
    };
    let key = change.key.clone();
    table.before.rows.retain(|candidate, _| candidate == &key);
    table.complete_read = false;
    validate_task_read(table, task)
}

pub(crate) fn validate_task_read(
    table: &TableTransition,
    task: &TaskRecord,
) -> Result<(), ShenkoError> {
    if table.complete_read || table.before.rows.len() != 1 || table.changes.len() != 1 {
        return Err(invalid("direct action must read exactly its target task"));
    }
    let change = &table.changes[0];
    let before = change
        .before
        .as_ref()
        .ok_or_else(|| invalid("direct action cannot create its task"))?;
    let Cell::Text(data) = column(table, before, "data", invalid)? else {
        return Err(invalid("native task body is not JSON"));
    };
    if table.before.rows.get(&change.key) != Some(before)
        || column(table, before, "task_id", invalid)? != &Cell::Text(task.task_id.to_string())
        || serde_json::from_str::<serde_json::Value>(data).map_err(invalid)?
            != serde_json::to_value(task)?
    {
        return Err(invalid(
            "direct action task differs from its frozen predecessor",
        ));
    }
    Ok(())
}

pub(crate) const CHILDREN_BY_OWNER_SQL: &str =
    "SELECT data FROM tasks WHERE json_extract(data,'$.owner.kind')='task' AND json_extract(data,'$.owner.id')=?1";

pub(crate) fn has_ordinary_children(
    conn: &Connection,
    task: EntityId,
) -> Result<bool, ShenkoError> {
    let mut statement = conn
        .prepare_cached(CHILDREN_BY_OWNER_SQL)
        .map_err(storage_error)?;
    let rows = statement
        .query_map([task.to_string()], |row| row.get::<_, String>(0))
        .map_err(storage_error)?;
    for row in rows {
        let child: TaskRecord =
            serde_json::from_str(&row.map_err(storage_error)?).map_err(invalid)?;
        if child.record_schema_version != 1 {
            return Err(invalid(
                "unsupported task schema in ordinary-child absence range",
            ));
        }
        if child.owner == (TaskOwner::Task { id: task }) && !child.background {
            return Ok(true);
        }
    }
    Ok(false)
}

const LOCAL_APPLICATION: &str = "SELECT data FROM control_materializations
        WHERE json_extract(data,'$.logical_result.ledger_id')=?1 AND json_extract(data,'$.logical_result.seq')=?2 LIMIT 2";

/// The one local application whose logical result is this commit.
pub(crate) fn local_application(conn: &Connection, logical: CommitRef) -> Result<Option<String>, ShenkoError> {
    let mut statement = conn.prepare_cached(LOCAL_APPLICATION)
        .map_err(storage_error)?;
    let mut records = statement
        .query_map(params![logical.ledger_id.to_string(), i64::try_from(logical.seq.0).map_err(invalid)?],
            |row| row.get::<_, String>(0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    if records.len() > 1 { return Err(invalid("multiple local applications share a logical result")); }
    Ok(records.pop())
}

impl Store {
    pub(crate) fn read_native_json<T: serde::de::DeserializeOwned>(
        &self,
        reference: &ObjectRef,
        codec: &str,
        major: u32,
    ) -> Result<T, ShenkoError> {
        typed_json(reference, codec, major)?;
        let bytes = self.cas.read_object(&reference.digest)?;
        if bytes.len() as u64 != reference.bytes || Digest::blake3(&bytes) != reference.digest {
            return Err(invalid("typed object bytes differ"));
        }
        serde_json::from_slice(&bytes).map_err(invalid)
    }

    pub(crate) fn local_native_fact(
        &self,
        conn: &Connection,
        logical: CommitRef,
        kind: &str,
    ) -> Result<Option<CanonicalFact>, ShenkoError> {
        let Some(raw) = local_application(conn, logical)? else { return Ok(None) };
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(invalid)?;
        let fact = CanonicalFact {
            admission: serde_json::from_value(value["admission"].clone()).map_err(invalid)?,
            transition_ref: serde_json::from_value(value["transition_ref"].clone())
                .map_err(invalid)?,
        };
        self.verify_local_native_fact(conn, &fact, logical)?;
        let envelope: serde_json::Value =
            self.read_native_json(&fact.admission.payload_ref, "commit-admission", 1)?;
        if envelope["action"]["kind"] != kind {
            return Ok(None);
        }
        Ok(Some(fact))
    }

    pub(crate) fn verify_local_native_fact(
        &self,
        conn: &Connection,
        fact: &CanonicalFact,
        logical: CommitRef,
    ) -> Result<(), ShenkoError> {
        let row: Option<(String, String, i64)> = conn.query_row(
            "SELECT action_id,data,updated_commit_seq FROM control_materializations WHERE conflict_key=?1",
            [&fact.admission.conflict_key], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(storage_error)?;
        let Some((action, raw, sequence)) = row else {
            return Err(conflict(
                "original control fact has no local application receipt",
            ));
        };
        let value: serde_json::Value = serde_json::from_str(&raw).map_err(invalid)?;
        let physical: CommitRef =
            serde_json::from_value(value["committed_at"].clone()).map_err(invalid)?;
        if action != fact.admission.action_id.to_string()
            || value["admission"] != serde_json::to_value(&fact.admission)?
            || value["logical_result"] != serde_json::to_value(logical)?
            || value["transition_ref"] != serde_json::to_value(&fact.transition_ref)?
            || i64::try_from(physical.seq.0).ok() != Some(sequence)
            || !admission_applied(conn, &fact.admission)?
        {
            return Err(invalid(
                "local control receipt differs from the original fact",
            ));
        }
        let committed: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM commit_log WHERE ledger_id=?1 AND seq=?2)",
                params![physical.ledger_id.to_string(), sequence],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        if !committed {
            return Err(invalid("local control receipt has no physical commit"));
        }
        let event_id = EntityId::derived(
            "commit-authority-admission-v1",
            fact.admission.conflict_key.as_bytes(),
        );
        let event: String = conn
            .query_row(
                "SELECT data FROM inbox_events WHERE event_id=?1",
                [event_id.to_string()],
                |row| row.get(0),
            )
            .map_err(storage_error)?;
        let event: serde_json::Value = serde_json::from_str(&event).map_err(invalid)?;
        if event["payload"]["committed_at"] != serde_json::to_value(logical)?
            || event["payload"]["transition_ref"] != serde_json::to_value(&fact.transition_ref)?
        {
            return Err(invalid(
                "shared applied fact has a different original result",
            ));
        }
        Ok(())
    }

    /// Retain the complete source root/creator relationship and independently
    /// check it against the immutable predecessor, without installing it.
    pub(crate) fn verify_direct_native_reads(
        &self,
        fact: &CanonicalFact,
        rows: &RowTransition,
        task: &TaskRecord,
        creator: &SubjectStep,
        childless: bool,
    ) -> Result<(), ShenkoError> {
        validate_subject_read(rows, creator)?;
        let envelope: serde_json::Value =
            self.read_native_json(&fact.admission.payload_ref, "commit-admission", 1)?;
        let expected: Vec<TaskRecord> =
            serde_json::from_value(envelope["expected_tasks"].clone()).map_err(invalid)?;
        let [target, root] = expected.as_slice() else {
            return Err(invalid("direct native reads omitted their source root"));
        };
        let head = &rows.original_head;
        if fact.admission.schema_version != 1
            || envelope["schema_version"] != 1
            || envelope["kind"] != "store.control_admission"
            || !same(target, task)?
            || task.owner
                != (TaskOwner::Task {
                    id: head.subject_root_task_id,
                })
            || root.task_id != head.subject_root_task_id
            || root.agent_id != task.agent_id
            || root.record_schema_version != 1
            || root.kind != "subject_root"
            || task.created_by_step_id != Some(creator.step_id)
            || creator.branch_id != head.branch_id
            || creator.commit_ref != Some(task.created_commit)
            || creator.decision_ref.as_ref() != Some(&task.input_ref)
            || envelope["expected_steps"] != serde_json::to_value([creator])?
            || envelope["snapshot_tasks"] != serde_json::json!([])
            || envelope["head"] != serde_json::to_value(head)?
            || envelope["source_ledger_id"] != serde_json::to_value(rows.source_ledger_id)?
            || fact.admission.conflict_aliases != vec![task_revision_position(task)]
            || fact.admission.required_unconsumed != vec![task_revision_position(root)]
        {
            return Err(invalid("direct native source ancestry differs"));
        }
        let reference: ObjectRef =
            serde_json::from_value(envelope["predecessor_ref"].clone()).map_err(invalid)?;
        let predecessor = self.inspect_direct_native_predecessor(
            &reference,
            &fact.admission,
            &expected,
            std::slice::from_ref(creator),
            childless.then_some(task.task_id),
        )?;
        if predecessor.source_ledger_id != rows.source_ledger_id
            || !same(&predecessor.original_head, head)?
        {
            return Err(invalid(
                "direct native reads differ from the sealed predecessor",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control_transition::{Image, Table};
    use std::collections::BTreeMap;

    fn table(columns: &[&str]) -> TableTransition {
        TableTransition {
            complete_read: false,
            read_range: None,
            read_selector: None,
            before: Image {
                table: Table {
                    name: "tasks".into(),
                    schema_digest: Digest::blake3(&b"test-schema"[..]),
                    columns: columns.iter().map(|column| (*column).into()).collect(),
                    key: vec![0],
                    local_sequence: None,
                },
                rows: BTreeMap::new(),
            },
            changes: Vec::new(),
        }
    }

    #[test]
    fn column_reports_missing_fields_through_the_callers_domain() {
        let table = table(&["task_id"]);
        let row = [Cell::Text("task".into())];
        let error = column(&table, &row[..], "data", |reason| {
            ShenkoError::other(format!("invalid canonical native arm: {reason}"))
        })
        .expect_err("missing columns must be rejected");
        assert!(matches!(
            error,
            ShenkoError::Other(message)
                if message == "invalid canonical native arm: missing tasks.data"
        ));
    }

    #[test]
    fn same_compares_json_values_and_source_errors_keep_storage_classification()
    -> Result<(), ShenkoError> {
        assert!(same(
            &serde_json::json!({"a": 1}),
            &serde_json::json!({"a": 1})
        )?);
        assert!(!same(
            &serde_json::json!({"a": 1}),
            &serde_json::json!({"a": 2})
        )?);

        let invalid_json = serde_json::from_str::<serde_json::Value>("{")
            .expect_err("invalid JSON");
        assert!(matches!(
            source_error(
                anyhow::Error::new(invalid_json),
                NativeErrorDomain::Dispatch
            ),
            ShenkoError::Storage(_)
        ));
        assert!(matches!(
            source_error(
                anyhow::Error::new(rusqlite::Error::InvalidQuery),
                NativeErrorDomain::T2
            ),
            ShenkoError::Storage(_)
        ));
        Ok::<(), ShenkoError>(())
    }

    #[test]
    fn source_errors_retain_each_native_domain_prefix() {
        for (domain, prefix) in [
            (NativeErrorDomain::Arm, "canonical native arm"),
            (NativeErrorDomain::Claim, "canonical native claim"),
            (NativeErrorDomain::Dispatch, "canonical native dispatch"),
            (NativeErrorDomain::T2, "canonical native T2"),
        ] {
            let error = source_error(anyhow::anyhow!("source failed"), domain);
            assert!(matches!(
                error,
                ShenkoError::Conflict(message) if message == format!("{prefix}: source failed")
            ));
        }
    }
}

#[cfg(test)]
mod lookup_tests {
    #[test]
    fn a_local_application_is_found_without_reading_the_table() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::initialize_schema(&conn).unwrap();
        let plan: String = conn.query_row(&format!("EXPLAIN QUERY PLAN {}", super::LOCAL_APPLICATION),
            ["ledger", "1"], |row| row.get(3)).unwrap();
        assert!(plan.contains("USING INDEX control_materializations_result"), "{plan}");
    }

    #[test]
    fn a_restart_finds_open_preparations_from_the_action_indexes() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::initialize_schema(&conn).unwrap();
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {}",
            crate::control_transition::UNAPPLIED_PREPARATIONS)).unwrap();
        let plan = statement.query_map([], |row| row.get::<_, String>(3)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap().join("\n");
        assert_eq!(plan.matches("USING COVERING INDEX").count(), 2, "{plan}");
        assert!(!plan.contains("SCAN control_prepared_transitions"), "{plan}");
    }

    #[test]
    fn a_restart_finds_old_requests_from_the_reselected_steps() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        crate::store::initialize_schema(&conn).unwrap();
        let mut statement = conn.prepare(&format!("EXPLAIN QUERY PLAN {}",
            crate::subject_request::RETIRED_INFERENCE_DEBTS)).unwrap();
        let plan = statement.query_map(["agent"], |row| row.get::<_, String>(3)).unwrap()
            .collect::<rusqlite::Result<Vec<_>>>().unwrap().join("\n");
        assert!(plan.contains("SCAN s USING INDEX subject_steps_reselected"), "{plan}");
        assert!(plan.contains("SEARCH a USING INDEX idx_subject_request_step"), "{plan}");
    }
}
