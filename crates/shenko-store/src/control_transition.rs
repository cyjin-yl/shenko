//! A chosen S1/native T2 is a frozen state transition, not a recipe to run again.
//!
//! Evaluate the ordinary transaction once in a rollback savepoint. SQLite's
//! authorizer records every table read by that evaluation and preupdate hooks
//! record actual writes. S1 v2 freezes whole-range digests and exact changed
//! rows; native v1 retains its complete witnesses for independent validation.
//! Direct native v3 rows bind the immutable creator by key and recheck the
//! current successor's structural binding, without freezing its S0 progress.
//! Seal the generated write bytes
//! (including random IDs and clock-dependent outcomes) before quorum admission.
//! Applying those bytes performs only SQLite writes, never a provider call.
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    sync::Arc,
};

use parking_lot::Mutex;
use rusqlite::{
    Connection, OptionalExtension, Transaction,
    hooks::{AuthAction, AuthContext, Authorization},
    params, params_from_iter,
    types::{Value, ValueRef},
};
#[cfg(test)]
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde::ser::SerializeSeq;
use shenko_types::{
    authority::{CommitAdmission, CommitAuthorityGrant},
    commit::{CommitReceipt, CommitRef, UpdatedEntity},
    error::ShenkoError,
    ids::{EntityId, LedgerSeq},
    object::{Digest, ObjectRef},
    subject::{SubjectBranchHead, SubjectStep, SubjectStepState},
    task::TaskRecord,
};

use crate::{
    Store,
    authority::{AdmissionPosition, AuthorityReservation, admission_materialized},
    store::{commit_error, storage_error},
};

pub(crate) const CODEC: &str = "store-s1-transition";
#[path = "control_transition_capture.rs"]
mod physical;
#[path = "control_transition_native_reads.rs"]
mod native_reads;
pub(crate) use native_reads::{NativeAncestry, NativeReadSelector};
pub(crate) const MAX_IMAGE_BYTES: usize = 64 * 1024 * 1024;
pub(crate) const NATIVE_SUBJECT_READ_SCHEMA: u32 = 3;
pub(crate) const NATIVE_OPERATION_READ_SCHEMA: u32 = 4;
pub(crate) const NATIVE_ANCESTRY_READ_SCHEMA: u32 = 5;
pub(crate) const NATIVE_DIRECT_COMPLETION_READ_SCHEMA: u32 = 6;
/// S1 transitions carrying one or more explicitly declared, typed `ReadScope`
/// predicates on `RangeImage`. Older readers that only recognize S1 v1/v2
/// fail-closed before materialization, while v2 retains whole-table semantics.
///
/// 7 knew only `InboxAuthorityBound`.
pub(crate) const INBOX_READ_RANGE_SCHEMA: u32 = 7;
pub(crate) const SCOPED_READ_RANGE_SCHEMA: u32 = 8;
/// 8 froze the whole tables of steps, staged inputs, retired inputs and
/// dispositions, which grow with every step the subject ever took.
pub(crate) const STEP_READ_RANGE_SCHEMA: u32 = 9;
/// 9 still froze every `authority.bound` event, one for each start the
/// subject ever had.
pub(crate) const DISPOSED_INBOX_READ_SCHEMA: u32 = 10;
/// The row formats that a step commit was ever sealed in.
pub(crate) const STEP_TRANSITION_SCHEMAS: [u32; 6] = [1, 2, INBOX_READ_RANGE_SCHEMA, SCOPED_READ_RANGE_SCHEMA,
    STEP_READ_RANGE_SCHEMA, DISPOSED_INBOX_READ_SCHEMA];
// Account all retained before/after rows and duplicated change cells together,
// before the eventual sealed JSON size is known. Untouched tables are not
// scanned. S1 complete-read ranges stream borrowed values into fixed digests.
pub(crate) const MAX_CAPTURE_BYTES: usize = 128 * 1024 * 1024;
const ROW_CAPTURE_REFUSAL: &str = "canonical Store transition: capture budget exceeded: row capture exceeds 128 MiB memory budget";
const IMAGE_CAPTURE_REFUSAL: &str = "canonical Store transition: read/write image exceeds 64 MiB admission budget";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub(crate) enum Cell {
    Null,
    Integer(i64),
    /// Preserve the exact SQLite floating-point representation.
    Real(u64),
    Text(String),
    Blob(Vec<u8>),
    LocalSequence,
}

impl Cell {
    fn read(value: ValueRef<'_>) -> Result<Self, ShenkoError> {
        Ok(match value {
            ValueRef::Null => Self::Null,
            ValueRef::Integer(value) => Self::Integer(value),
            ValueRef::Real(value) => Self::Real(value.to_bits()),
            ValueRef::Text(value) => Self::Text(
                std::str::from_utf8(value)
                    .map_err(|_| conflict("non-UTF8 SQLite text"))?
                    .to_owned(),
            ),
            ValueRef::Blob(value) => Self::Blob(value.to_vec()),
        })
    }

    fn sql(&self, sequence: LedgerSeq) -> Result<Value, ShenkoError> {
        Ok(match self {
            Self::Null => Value::Null,
            Self::Integer(value) => Value::Integer(*value),
            Self::Real(value) => Value::Real(f64::from_bits(*value)),
            Self::Text(value) => Value::Text(value.clone()),
            Self::Blob(value) => Value::Blob(value.clone()),
            Self::LocalSequence => Value::Integer(
                i64::try_from(sequence.0)
                    .map_err(|_| conflict("local sequence exceeds SQLite integer range"))?,
            ),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Table {
    pub name: String,
    pub schema_digest: Digest,
    pub columns: Vec<String>,
    pub key: Vec<usize>,
    pub local_sequence: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Image {
    pub table: Table,
    pub rows: BTreeMap<String, Vec<Cell>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Change {
    pub key: String,
    pub before: Option<Vec<Cell>>,
    pub after: Option<Vec<Cell>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TableTransition {
    /// Table reads bind a complete range, including absence. Insert-only writes
    /// bind just their target keys, so unrelated parked replica tasks survive.
    pub complete_read: bool,
    /// S1 v2 retains a streaming digest of a complete read range. It has the
    /// same conservative absence/range semantics as v1, without serializing
    /// unrelated historical rows. Native v1 witnesses are unchanged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_range: Option<RangeImage>,
    /// Version 4/5 native readers name their bounded operation/owner predicate.
    /// This never carries SQL and must exactly match the action's typed plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_selector: Option<NativeReadSelector>,
    pub before: Image,
    pub changes: Vec<Change>,
}

/// A typed, closed predicate for one transition's frozen read range.
///
/// The sealed transition carries the scope and application re-uses it verbatim,
/// so the captured range and its check can never disagree about which rows the
/// evaluated body depended on. Every variant names a predicate the transition
/// body itself reads; no open SQL text travels inside a sealed object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum ReadScope {
    /// The subject root actor's original `authority.bound` bindings for one
    /// agent. Store-internal `authority.admission_applied` receipts are outside
    /// this scope: S1 authority checks freeze only the bound events, and every
    /// sibling canonical apply writes exactly one admission receipt.
    InboxAuthorityBound { agent_id: EntityId },
    /// The events the step disposes. A binding by another writer moves the
    /// branch head and `subject_authority_bindings`, and both fence the step.
    DisposedInbox { event_ids: Vec<EntityId> },
    /// The end of the branch history that S1 appends to. Its facts are
    /// immutable, so the last one stands for all of them. A fact that another
    /// writer appends after this preparation takes a position behind the
    /// prepared rows (`Store::next_free_session_seq`).
    HistoryEnd { session_id: EntityId, seq: i64 },
    /// The intents of the committed step. Only a step commit inserts intents,
    /// and the head row fences those. The dispatchers settle earlier intents
    /// at any time.
    StepIntents { step_id: EntityId },
    /// The journal stream of the branch's model results. Children and seats
    /// write their own streams.
    ModelResultStream { stream_id: String },
    /// The position of the committed step in that stream.
    ModelResultUnit { stream_id: String, step_no: i64 },
    /// The child messages whose disposition the step commits.
    DisposedChildDialogue { message_ids: Vec<EntityId> },
    /// The committed step itself. Of other steps the body reads only the
    /// identity, branch and number, which never change; the head row fences
    /// new steps of the branch.
    CommittedStep { step_id: EntityId },
    /// The inputs staged for the committed step. An earlier input that the
    /// decision names is found inside the frozen history, where links are
    /// only ever added behind the end.
    StagedInputs { step_id: EntityId },
    /// Whether the plan of the committed step was retired.
    StepInputRetirement { step_id: EntityId },
    /// Every disposition, on any branch, of the events the step disposes.
    DisposedEvents { event_ids: Vec<EntityId> },
}

impl ReadScope {
    pub(crate) fn table(&self) -> &'static str {
        match self {
            Self::InboxAuthorityBound { .. } | Self::DisposedInbox { .. } => "inbox_events",
            Self::HistoryEnd { .. } => "session_events",
            Self::StepIntents { .. } => "subject_intents",
            Self::ModelResultStream { .. } => "content_streams",
            Self::ModelResultUnit { .. } => "content_stream_units",
            Self::DisposedChildDialogue { .. } => "child_subject_dialogue",
            Self::CommittedStep { .. } => "subject_steps",
            Self::StagedInputs { .. } => "subject_raw_inputs",
            Self::StepInputRetirement { .. } => "subject_input_retirements",
            Self::DisposedEvents { .. } => "subject_event_dispositions",
        }
    }

    fn schema(&self) -> u32 {
        match self {
            Self::InboxAuthorityBound { .. } => INBOX_READ_RANGE_SCHEMA,
            Self::HistoryEnd { .. } | Self::StepIntents { .. } | Self::ModelResultStream { .. }
                | Self::ModelResultUnit { .. } | Self::DisposedChildDialogue { .. } => SCOPED_READ_RANGE_SCHEMA,
            Self::CommittedStep { .. } | Self::StagedInputs { .. } | Self::StepInputRetirement { .. }
                | Self::DisposedEvents { .. } => STEP_READ_RANGE_SCHEMA,
            Self::DisposedInbox { .. } => DISPOSED_INBOX_READ_SCHEMA,
        }
    }

    /// Whether this scope names the subject, branch and step of `head`.
    fn belongs_to(&self, head: &SubjectBranchHead) -> bool {
        let stream = || crate::content_stream::model_result_stream(head.agent_id, &head.branch_id.0.to_string());
        match self {
            Self::InboxAuthorityBound { agent_id } => *agent_id == head.agent_id,
            Self::HistoryEnd { session_id, .. } => session_id.0 == head.branch_id.0,
            Self::StepIntents { step_id } | Self::CommittedStep { step_id } | Self::StagedInputs { step_id }
                | Self::StepInputRetirement { step_id } => *step_id == head.next_step_id,
            Self::ModelResultStream { stream_id } => *stream_id == stream(),
            Self::ModelResultUnit { stream_id, step_no } => *stream_id == stream()
                && u64::try_from(*step_no).ok() == head.committed_step_no.checked_add(1),
            Self::DisposedChildDialogue { .. } | Self::DisposedEvents { .. } | Self::DisposedInbox { .. } => true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RangeImage {
    pub before: Digest,
    pub after: Digest,
    /// Absent for the original whole-table range. Present only when the
    /// transition body read this typed sub-range instead of every row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<ReadScope>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct RowTransition {
    pub(crate) schema_version: u32,
    pub(crate) action_id: EntityId,
    pub(crate) input_digest: Digest,
    pub(crate) source_ledger_id: EntityId,
    pub(crate) original_head: SubjectBranchHead,
    pub(crate) result_commit: CommitRef,
    pub(crate) created_at: chrono::DateTime<chrono::Utc>,
    pub(crate) updated: Vec<UpdatedEntity>,
    /// Typed references extracted from SQL text/JSON cells. Keeping these
    /// explicit makes the accepted value's ordinary CAS walk complete.
    object_roots: Vec<ObjectRef>,
    pub(crate) tables: Vec<TableTransition>,
}

pub(crate) struct RowTransitionInput<'a> {
    pub action_id: EntityId,
    pub input_digest: Digest,
    pub head: &'a SubjectBranchHead,
}

pub(crate) struct PreparedTransition {
    pub admission: CommitAdmission,
    pub transition_ref: ObjectRef,
}

impl RowTransition {
    /// The subject head a child action read. `follows_prepared_head` decides
    /// whether the live one continues it, so the row itself may have moved.
    fn followed_head(&self, table: &TableTransition) -> bool {
        matches!(self.schema_version, NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA)
            && table.changes.is_empty()
            && table.before.table.name == "subject_branch_heads"
    }

    fn validate_capture_shape(&self) -> Result<(), ShenkoError> {
        if !matches!(self.schema_version, NATIVE_OPERATION_READ_SCHEMA | NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA)
            && self.tables.iter().any(|table| table.read_selector.is_some())
        {
            return Err(invalid("older row schema cannot carry native read selectors"));
        }
        for table in &self.tables {
            if let Some(scope) = table.read_range.as_ref().and_then(|range| range.scope.as_ref()) {
                if !table.complete_read || scope.table() != table.before.table.name {
                    return Err(invalid("read scope differs from its complete read table"));
                }
                if !scope.belongs_to(&self.original_head) {
                    return Err(invalid("read scope subject differs from original branch head"));
                }
            }
        }
        match self.schema_version {
            1 if self.tables.iter().all(|table| table.read_range.is_none()) => Ok(()),
            2 if self.tables.iter().all(|table| table.complete_read == table.read_range.is_some()
                && table.read_range.as_ref().is_none_or(|range| range.scope.is_none())
                && table.before.rows.keys().all(|key| table.changes.iter().any(|change| &change.key == key))) => Ok(()),
            INBOX_READ_RANGE_SCHEMA | SCOPED_READ_RANGE_SCHEMA | STEP_READ_RANGE_SCHEMA | DISPOSED_INBOX_READ_SCHEMA if self.tables.iter().any(|table|
                table.read_range.as_ref().is_some_and(|range| range.scope.is_some()))
                && self.tables.iter().all(|table| table.complete_read == table.read_range.is_some()
                    && table.read_range.as_ref().and_then(|range| range.scope.as_ref())
                        .is_none_or(|scope| scope.schema() <= self.schema_version)
                    && table.before.rows.keys().all(|key| table.changes.iter().any(|change| &change.key == key))) => Ok(()),
            NATIVE_SUBJECT_READ_SCHEMA | NATIVE_OPERATION_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA
                if self.tables.iter().all(|table| table.read_range.is_none()
                    && table.read_selector.as_ref().is_none_or(|selector|
                        !table.complete_read && selector.table_name() == table.before.table.name))
                && matches!(self.tables.iter().filter(|table| table.before.table.name == "subject_steps")
                    .collect::<Vec<_>>().as_slice(), [table] if !table.complete_read
                        && table.changes.is_empty() && table.before.rows.len() == 1)
                && (self.schema_version != NATIVE_DIRECT_COMPLETION_READ_SCHEMA
                    || matches!(self.tables.iter().filter(|table| self.followed_head(table))
                        .collect::<Vec<_>>().as_slice(), [table] if table.changes.is_empty() && table.before.rows.len() == 1
                            && table.read_selector == Some(NativeReadSelector::DirectCompletionHead {
                                agent_id: self.original_head.agent_id,
                            }))) => Ok(()),
            NATIVE_ANCESTRY_READ_SCHEMA if self.tables.iter().all(|table|
                table.read_range.is_none() && table.read_selector.as_ref().is_none_or(|selector|
                    !table.complete_read && selector.table_name() == table.before.table.name)) => Ok(()),
            _ => Err(invalid("unsupported row capture schema or read witness")),
        }
    }

    /// Narrowed ranges are allowed only for the exact predicates derived from
    /// the independently validated native plan; neither omission nor a wider
    /// set of ad-hoc point selectors is a supported action format.
    pub(crate) fn validate_native_read_selectors(&self, expected: &[NativeReadSelector]) -> Result<(), ShenkoError> {
        let actual = self.tables.iter().filter_map(|table| table.read_selector.as_ref()).collect::<Vec<_>>();
        if !matches!(self.schema_version, NATIVE_OPERATION_READ_SCHEMA | NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA) {
            return if actual.is_empty() { Ok(()) } else { Err(invalid("legacy native read selector")) };
        }
        if actual.len() != expected.len() || expected.is_empty()
            || expected.iter().any(|selector| actual.iter().filter(|actual| **actual == selector).count() != 1)
        {
            return Err(invalid("native read selectors differ from the original action plan"));
        }
        Ok(())
    }

    /// Check the complete frozen predecessor and apply its exact writes atomically.
    pub(crate) fn apply_rows(
        &self,
        tx: &Transaction<'_>,
        sequence: LedgerSeq,
    ) -> Result<(), ShenkoError> {
        let _phase = crate::timing::Phase::bound("materialize.rows", crate::timing::Binding {
            subject_id: Some(self.original_head.agent_id), action_id: Some(self.action_id),
            ..Default::default()
        });
        let mut direct_head = self.check_predecessor(tx)?;
        let _writes = crate::timing::Phase::new("materialize.writes");
        tx.execute_batch("PRAGMA defer_foreign_keys=ON")
            .map_err(storage_error)?;
        let physical = physical::Observer::start(tx, BTreeMap::new(), BTreeSet::new(), false);
        for table in &self.tables {
            apply_table(tx, table, sequence)?;
        }
        let mut physical = physical.finish();
        if let Some(error) = physical.refusal.take() { return Err(error); }
        drop(_writes);
        let _postconditions = crate::timing::Phase::new("materialize.postconditions");
        for table in &self.tables {
            if self.followed_head(table) {
                if direct_head.take() != Some(current_image(tx, table, self.schema_version)?) {
                    return Err(invalid("native action changed the live subject head"));
                }
                continue;
            }
            let mut expected = table.before.clone();
            for change in &table.changes {
                if let Some(after) = &change.after {
                    expected.rows.insert(change.key.clone(), after.clone());
                } else {
                    expected.rows.remove(&change.key);
                }
            }
            // The precondition proved the range of an untouched table already.
            let range_differs = match &table.read_range {
                Some(range) if !physical.tables.contains(&expected.table.name) => range.after != range.before,
                Some(range) => read_range_digest(tx, &expected.table, range.scope.as_ref())? != range.after,
                None => false,
            };
            if current_image(tx, table, self.schema_version)? != expected || range_differs {
                return Err(invalid(format!("applied writes differ from frozen result for {}", expected.table.name)));
            }
        }
        Ok(())
    }

    /// Does every row and range this transition was computed from still stand?
    /// Returns the live subject head when the transition only followed it.
    fn check_predecessor(&self, tx: &Transaction<'_>) -> Result<Option<Image>, ShenkoError> {
        let _phase = crate::timing::Phase::new("materialize.preconditions");
        self.validate_capture_shape()?;
        if matches!(self.schema_version, NATIVE_SUBJECT_READ_SCHEMA | NATIVE_OPERATION_READ_SCHEMA
            | NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA) {
            // The source evaluation calls read_subject even though it uses
            // only the returned head. Retain its successor existence, parent,
            // branch, epoch, generation and paused-boundary checks on every
            // receiver, in this same transaction. S0 state/input changes are
            // not dependencies of the separately proven native delegation.
            let (head, _) = crate::store::read_subject(tx, self.original_head.agent_id)?;
            let same_head = if matches!(self.schema_version, NATIVE_ANCESTRY_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA) {
                follows_prepared_head(tx, &self.original_head, &head)?
            } else {
                serde_json::to_value(&head)? == serde_json::to_value(&self.original_head)?
            };
            if !same_head {
                return Err(conflict(if self.schema_version == NATIVE_ANCESTRY_READ_SCHEMA {
                    "native subject predecessor differs"
                } else { "direct native subject predecessor differs" }));
            }
        }
        let required_tables: BTreeSet<&str> = self
            .tables
            .iter()
            .map(|table| table.before.table.name.as_str())
            .collect();
        let actual_layouts = layouts_for_tables(tx, &required_tables)?;
        let mut seen = BTreeSet::new();
        let mut direct_head = None;
        for table in &self.tables {
            let expected = &table.before;
            if !seen.insert(expected.table.name.clone()) {
                return Err(invalid("duplicate transition table"));
            }
            if actual_layouts.get(&expected.table.name) != Some(&expected.table) {
                return Err(conflict(format!("predecessor/schema differs for {}", expected.table.name)));
            }
            let actual = current_image(tx, table, self.schema_version)?;
            if self.followed_head(table) {
                direct_head = Some(actual);
            } else if actual != *expected {
                return Err(conflict(format!(
                    "predecessor/schema differs for {}",
                    expected.table.name
                )));
            }
        }
        // Preserve an actual read/hash error, rather than treating it as a
        // matching predecessor or silently weakening the range condition. A
        // scoped witness re-uses its sealed predicate when it is applied.
        for table in &self.tables {
            if let Some(range) = &table.read_range
                && read_range_digest(tx, &table.before.table, range.scope.as_ref())? != range.before
            {
                return Err(conflict(format!("read range differs for {}", table.before.table.name)));
            }
        }
        Ok(direct_head)
    }

    /// Bind the frozen rows to the public S1 identities, independently of the
    /// producer that captured them. The remaining SQL rows are exact deltas;
    /// head, committed result and successor may never be omitted or renamed.
    pub(crate) fn validate_result(
        &self,
        step: &SubjectStep,
        head: &SubjectBranchHead,
        next: EntityId,
    ) -> Result<(), ShenkoError> {
        if step.state != shenko_types::subject::SubjectStepState::Committed
            || step.step_id != head.next_step_id
            || step.branch_id != head.branch_id
            || step.expected_parent_commit != head.committed_at
            || step.controller_epoch != head.controller_epoch
            || step.software_generation != head.software_generation
            || next == step.step_id
        {
            return Err(invalid("result is not the original committed S1 position"));
        }
        let mut committed = step.clone();
        committed.commit_ref = Some(self.result_commit);
        let mut advanced = head.clone();
        advanced.committed_step_no = step.step_no;
        advanced.committed_step_id = Some(step.step_id);
        advanced.committed_at = self.result_commit;
        advanced.next_step_id = next;
        advanced.record_revision = shenko_types::ids::RecordRevision(
            head.record_revision
                .0
                .checked_add(1)
                .ok_or_else(|| invalid("head revision exhausted"))?,
        );
        let successor = SubjectStep {
            step_id: next,
            branch_id: head.branch_id.clone(),
            step_no: step
                .step_no
                .checked_add(1)
                .ok_or_else(|| invalid("step number exhausted"))?,
            expected_parent_commit: self.result_commit,
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            state: shenko_types::subject::SubjectStepState::Planned,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: shenko_types::ids::RecordRevision(0),
            created_by_step_id: Some(step.step_id),
        };
        for (table_name, id_column, id, expected, inserts) in [
            (
                "subject_branch_heads",
                "agent_id",
                head.agent_id,
                serde_json::to_value(&advanced)?,
                false,
            ),
            (
                "subject_steps",
                "step_id",
                step.step_id,
                serde_json::to_value(&committed)?,
                false,
            ),
            (
                "subject_steps",
                "step_id",
                next,
                serde_json::to_value(&successor)?,
                true,
            ),
        ] {
            let table = self
                .tables
                .iter()
                .find(|table| table.before.table.name == table_name)
                .ok_or_else(|| invalid("missing S1 result table"))?;
            if !table.complete_read {
                return Err(invalid("S1 predecessor is not a complete read"));
            }
            let column = table
                .before
                .table
                .columns
                .iter()
                .position(|name| name == id_column)
                .ok_or_else(|| invalid("missing identity column"))?;
            let data = table
                .before
                .table
                .columns
                .iter()
                .position(|name| name == "data")
                .ok_or_else(|| invalid("missing result data"))?;
            let change = table
                .changes
                .iter()
                .find(|change| {
                    change.after.as_ref().and_then(|row| row.get(column))
                        == Some(&Cell::Text(id.to_string()))
                })
                .ok_or_else(|| invalid("missing original S1 result identity"))?;
            let Some(Cell::Text(json)) = change.after.as_ref().and_then(|row| row.get(data)) else {
                return Err(invalid("missing frozen result bytes"));
            };
            if change.before.is_none() != inserts
                || serde_json::from_str::<serde_json::Value>(json)? != expected
            {
                return Err(invalid(
                    "S1 result rows differ from their admitted identities",
                ));
            }
        }
        let updated = self
            .updated
            .iter()
            .map(|entity| (entity.entity_id, entity.record_revision))
            .collect::<Vec<_>>();
        if updated
            != vec![
                (step.step_id, step.record_revision),
                (head.agent_id, advanced.record_revision),
                (next, successor.record_revision),
            ]
        {
            return Err(invalid("S1 receipt identities differ"));
        }
        Ok(())
    }
}

fn invalid(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::other(format!("invalid canonical Store transition: {reason}"))
}

fn conflict(reason: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::conflict(format!("canonical Store transition: {reason}"))
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(crate) fn local_table(name: &str) -> bool {
    matches!(
        name,
        "schema_version"
            | "commit_log"
            | "commit_lines"
            | "commit_writers"
            | "ledger_identity"
            | "commit_authority_policy"
            | "subject_authority_bindings"
            | "subject_dispatch_owner"
            | "control_prepared_transitions"
            | "control_step_first_orders"
            | "control_recovery_progress"
            | "control_materializations"
            | "native_evidence_materializations"
            | "native_evidence_seal_debts"
            | "native_evidence_deliveries"
            | "local_installation_provisioning"
            | "local_model_health"
            | "local_ended_inferences"
            | "local_finished_calls"
            | "local_call_pages"
            | "local_known_reasoning"
            | "local_obligation_free_decisions"
            | "local_boundary_notices"
            | "stream_packs"
            | "stream_pack_messages"
            | "cognition_stamp_counter"
            | "cognition_fingerprint_memos"
            | "fts_index_state"
    )
}

/// These two tables invalidate a local context cache. They are rebuilt by
/// factual row triggers and their counters have no cross-ledger meaning.
fn execution_projection(name: &str) -> bool {
    matches!(name, "context_execution_clock" | "context_execution_revisions")
}

fn execution_projection_trigger(accessor: Option<&str>) -> bool {
    accessor.and_then(|name| name.strip_prefix("context_revision_"))
        .and_then(|name| name.rsplit_once('_'))
        .is_some_and(|(table, operation)| matches!(table,
            "subject_intents" | "tasks" | "memory_intents" | "task_results" | "operations")
            && matches!(operation, "insert" | "update" | "delete"))
}

fn verified_projection_triggers(conn: &Connection) -> Result<BTreeMap<String, String>, ShenkoError> {
    let mut stmt = conn
        .prepare(
            "SELECT name, tbl_name, sql FROM main.sqlite_master \
             WHERE type='trigger' AND name LIKE 'context_revision_%' AND sql IS NOT NULL",
        )
        .map_err(storage_error)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    let mut verified = BTreeMap::new();
    for (name, tbl_name, sql) in rows {
        if execution_projection_trigger(Some(&name)) {
            if !crate::subject_state::canonical_projection_trigger(&name, &tbl_name, &sql) {
                return Err(conflict("non-canonical execution projection trigger"));
            }
            verified.insert(name, tbl_name);
        }
    }
    Ok(verified)
}

/// Triggers of the scoped tables that name their own table only in their `ON`
/// clause: they see the changed row through NEW and OLD and no other row.
fn own_row_triggers(conn: &Connection, scopes: &BTreeMap<String, ReadScope>) -> Result<BTreeMap<String, String>, ShenkoError> {
    let mut statement = conn.prepare(
        "SELECT name,sql FROM main.sqlite_master WHERE type='trigger' AND tbl_name=?1 AND sql IS NOT NULL")
        .map_err(storage_error)?;
    let mut own = BTreeMap::new();
    for table in scopes.keys() {
        let rows = statement.query_map([table], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(storage_error)?;
        for row in rows {
            let (name, sql) = row.map_err(storage_error)?;
            let names = sql.split(|character: char| !character.is_alphanumeric() && character != '_')
                .filter(|word| word.eq_ignore_ascii_case(table)).count();
            if names == 1 { own.insert(name, table.clone()); }
        }
    }
    Ok(own)
}

fn layouts(conn: &Connection) -> Result<BTreeMap<String, Table>, ShenkoError> {
    layouts_filtered(conn, None)
}

fn layouts_for_tables(
    conn: &Connection,
    only: &BTreeSet<&str>,
) -> Result<BTreeMap<String, Table>, ShenkoError> {
    layouts_filtered(conn, Some(only))
}

fn layouts_filtered(
    conn: &Connection,
    only: Option<&BTreeSet<&str>>,
) -> Result<BTreeMap<String, Table>, ShenkoError> {
    // table_list distinguishes virtual/shadow FTS projections from base facts.
    // Triggers rebuild those and the local execution invalidation index from
    // the exact admitted base writes; freezing the index would apply it twice.
    let mut stmt = conn.prepare_cached("SELECT name FROM pragma_table_list WHERE schema='main' AND type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
        .map_err(storage_error)?;
    let names = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(storage_error)?;
    drop(stmt);
    // Load all main.sqlite_master entries in one scan instead of issuing one
    // SELECT per table. Ordering by (tbl_name, type, name) preserves the exact
    // per-table ORDER BY type, name sequence used in schema_digest.
    let mut master_stmt = conn.prepare_cached(
        "SELECT tbl_name, type, name, sql FROM main.sqlite_master WHERE sql IS NOT NULL ORDER BY tbl_name, type, name",
    ).map_err(storage_error)?;
    let mut master_by_table: std::collections::HashMap<String, Vec<(String, String, String)>> =
        std::collections::HashMap::new();
    let mut master_rows = master_stmt.query([]).map_err(storage_error)?;
    while let Some(row) = master_rows.next().map_err(storage_error)? {
        let tbl_name: String = row.get(0).map_err(storage_error)?;
        let kind: String = row.get(1).map_err(storage_error)?;
        let sql: String = row.get(3).map_err(storage_error)?;
        // A frozen S1/T2 from before this migration must still apply. Never
        // ignore a same-named replacement, a UNIQUE index or a trigger.
        // schema_fingerprint still observes all DDL during capture.
        if kind == "index" && sql.strip_prefix("CREATE INDEX ")
            .is_some_and(|ddl| crate::migrations::LOCAL_SEEKS.contains(&ddl))
        {
            continue;
        }
        master_by_table.entry(tbl_name).or_default().push((kind, row.get(2).map_err(storage_error)?, sql));
    }
    drop(master_rows);
    drop(master_stmt);
    let mut projection_schema: Vec<(String, String, String)> = Vec::new();
    for proj in ["context_execution_clock", "context_execution_revisions"] {
        if let Some(entries) = master_by_table.get(proj) {
            projection_schema.extend(entries.iter().cloned());
        }
    }
    let mut tables = BTreeMap::new();
    for name in names {
        if local_table(&name) || execution_projection(&name) {
            continue;
        }
        if only.is_some_and(|wanted| !wanted.contains(name.as_str())) {
            continue;
        }
        let mut columns = conn
            .prepare_cached(&format!("PRAGMA table_info({})", quoted(&name)))
            .map_err(storage_error)?;
        let columns = columns
            .query_map([], |row| {
                Ok((row.get::<_, String>(1)?, row.get::<_, i64>(5)?))
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let mut key = columns
            .iter()
            .enumerate()
            .filter(|(_, (_, ordinal))| *ordinal > 0)
            .map(|(index, (_, ordinal))| (*ordinal, index))
            .collect::<Vec<_>>();
        key.sort_unstable();
        let mut schema = master_by_table.remove(&name).unwrap_or_default();
        if schema.iter().any(|(kind, name, _)| kind == "trigger"
            && execution_projection_trigger(Some(name)))
        {
            // The receiver regenerates this local index through these row
            // triggers. Bind its schema too: a new secondary trigger on the
            // projection must not introduce writes outside the frozen result.
            schema.extend(projection_schema.iter().cloned());
            schema.sort();
        }
        let local_sequence = crate::cognition::control_local_sequence(&name)
            .and_then(|local| columns.iter().position(|(column, _)| column == local));
        tables.insert(
            name.clone(),
            Table {
                name,
                schema_digest: Digest::blake3(&serde_json::to_vec(&schema)?),
                columns: columns.into_iter().map(|(name, _)| name).collect(),
                key: key.into_iter().map(|(_, index)| index).collect(),
                local_sequence,
            },
        );
    }
    Ok(tables)
}

struct KeyCells<'a> {
    table: &'a Table,
    values: &'a [Cell],
}

impl Serialize for KeyCells<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut sequence = serializer.serialize_seq(Some(self.table.key.len()))?;
        for &index in &self.table.key {
            let cell = self.values.get(index)
                .ok_or_else(|| <S::Error as serde::ser::Error>::custom("key index outside row"))?;
            sequence.serialize_element(cell)?;
        }
        sequence.end()
    }
}

/// Serde may expand a text/blob key many times beyond its SQL byte length.
/// Count through a bounded sink before allocating the exact output buffer.
/// The same writer bounds the second, purely representational serialization;
/// neither pass calls the transaction's semantic evaluation callback.
struct JsonWriter<W> {
    inner: W,
    limit: usize,
    written: usize,
    exceeded: bool,
}

impl<W: Write> Write for JsonWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.limit.saturating_sub(self.written) {
            self.exceeded = true;
            return Err(io::Error::other("canonical JSON budget exhausted"));
        }
        let written = self.inner.write(bytes)?;
        self.written += written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

fn json_size<T: Serialize + ?Sized>(
    value: &T,
    limit: usize,
    refusal: &'static str,
) -> Result<usize, ShenkoError> {
    let mut writer = JsonWriter { inner: io::sink(), limit, written: 0, exceeded: false };
    let result = serde_json::to_writer(&mut writer, value);
    if writer.exceeded {
        return Err(ShenkoError::conflict(refusal));
    }
    result?;
    Ok(writer.written)
}

fn json_bytes<T: Serialize + ?Sized>(value: &T, size: usize) -> Result<Vec<u8>, ShenkoError> {
    let mut writer = JsonWriter {
        inner: Vec::with_capacity(size), limit: size, written: 0, exceeded: false,
    };
    let result = serde_json::to_writer(&mut writer, value);
    if writer.exceeded {
        return Err(invalid("immutable JSON changed after measurement"));
    }
    result?;
    if writer.written != size {
        return Err(invalid("immutable JSON changed after measurement"));
    }
    Ok(writer.inner)
}

fn key_with_budget(
    table: &Table,
    values: &[Cell],
    remaining: &mut usize,
) -> Result<String, ShenkoError> {
    if values.len() != table.columns.len() || table.key.is_empty() {
        return Err(invalid(format!(
            "{} has no complete stable primary key",
            table.name
        )));
    }
    for &index in &table.key {
        let cell = values.get(index).ok_or_else(|| invalid("key index outside row"))?;
        if matches!(cell, Cell::Null | Cell::LocalSequence) {
            return Err(invalid("null or local primary key"));
        }
    }
    let cells = KeyCells { table, values };
    let size = json_size(&cells, *remaining, ROW_CAPTURE_REFUSAL)?;
    charge_image(remaining, size)?;
    String::from_utf8(json_bytes(&cells, size)?)
        .map_err(|error| invalid(format!("JSON key is not UTF-8: {error}")))
}

fn key(table: &Table, values: &[Cell]) -> Result<String, ShenkoError> {
    let mut remaining = MAX_CAPTURE_BYTES;
    key_with_budget(table, values, &mut remaining)
}

fn image(conn: &Connection, table: &Table) -> Result<Image, ShenkoError> {
    let mut remaining = MAX_CAPTURE_BYTES;
    image_with_budget(conn, table, &mut remaining)
}

fn charge_image(remaining: &mut usize, bytes: usize) -> Result<(), ShenkoError> {
    *remaining = remaining
        .checked_sub(bytes)
        .ok_or_else(|| ShenkoError::conflict(ROW_CAPTURE_REFUSAL))?;
    Ok(())
}

fn sealed_image_bytes<T: Serialize + ?Sized>(value: &T) -> Result<Vec<u8>, ShenkoError> {
    let size = json_size(value, MAX_IMAGE_BYTES, IMAGE_CAPTURE_REFUSAL)?;
    json_bytes(value, size)
}

/// These two pre-preparation capacity refusals preserve a precise diagnostic.
/// S1 alone may then attempt its original plan through ordinary ordered
/// admission. Prepared/chosen transitions and native execution never use it.
pub(crate) fn capture_budget_refusal(error: &ShenkoError) -> bool {
    matches!(error, ShenkoError::Conflict(message)
        if message == ROW_CAPTURE_REFUSAL || message == IMAGE_CAPTURE_REFUSAL)
}

/// The bounded S1 seal attempts all lost what they were computed from: between
/// the capture rollback and the final BEGIN IMMEDIATE a writer took the commit
/// number the plan was given, or moved a row the plan froze. This is a
/// transient fact about the window, not a wrong step: a caller holding the
/// durable ResultRecorded step may retry the same commit, which revalidates
/// head, step and authority on every attempt.
const SNAPSHOT_KEPT_CHANGING: &str = "prepared step transition snapshot kept changing";

/// The canonical transient S1 seal-window conflict.
pub fn s1_snapshot_conflict() -> ShenkoError {
    ShenkoError::conflict(SNAPSHOT_KEPT_CHANGING)
}

/// Exact identification of the transient S1 seal-window conflict. Only this
/// one says the step itself is still valid and the commit may be retried;
/// never match any other Conflict text as transient.
pub fn is_s1_snapshot_conflict(error: &ShenkoError) -> bool {
    matches!(error, ShenkoError::Conflict(message) if message == SNAPSHOT_KEPT_CHANGING)
}

fn image_with_budget(
    conn: &Connection,
    table: &Table,
    remaining: &mut usize,
) -> Result<Image, ShenkoError> {
    let table_bytes = json_size(table, *remaining, ROW_CAPTURE_REFUSAL)?;
    charge_image(remaining, table_bytes)?;
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {} FROM {}",
            table
                .columns
                .iter()
                .map(|column| quoted(column))
                .collect::<Vec<_>>()
                .join(","),
            quoted(&table.name)
        ))
        .map_err(storage_error)?;
    let mut query = stmt.query([]).map_err(storage_error)?;
    let mut rows = BTreeMap::new();
    while let Some(row) = query.next().map_err(storage_error)? {
        // Row containers and the BTree node have overhead even for empty
        // values. Check variable-size SQLite values before making owned copies.
        charge_image(remaining, 128)?;
        let cell_bytes = table.columns.len().checked_mul(std::mem::size_of::<Cell>())
            .ok_or_else(|| ShenkoError::conflict(ROW_CAPTURE_REFUSAL))?;
        charge_image(remaining, cell_bytes)?;
        let mut values = Vec::with_capacity(table.columns.len());
        for index in 0..table.columns.len() {
            if Some(index) == table.local_sequence {
                values.push(Cell::LocalSequence);
            } else {
                let value = row.get_ref(index).map_err(storage_error)?;
                let bytes = match value {
                    ValueRef::Text(text) => text.len(),
                    ValueRef::Blob(bytes) => bytes.len(),
                    _ => 0,
                };
                charge_image(remaining, bytes)?;
                values.push(Cell::read(value)?);
            }
        }
        let key = key_with_budget(table, &values, remaining)?;
        if rows.insert(key, values).is_some() {
            return Err(invalid("duplicate primary key"));
        }
    }
    Ok(Image {
        table: table.clone(),
        rows,
    })
}

#[derive(Default)]
struct Accesses {
    reads: BTreeSet<String>,
    indirect_reads: BTreeSet<String>,
    writes: BTreeSet<String>,
    refusal: Option<&'static str>,
}

struct Authorizer<'a>(&'a Connection);
impl Drop for Authorizer<'_> {
    fn drop(&mut self) {
        self.0
            .authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
    }
}

fn observe(
    conn: &Connection,
    accesses: Arc<Mutex<Accesses>>,
    main_objects: BTreeSet<String>,
    verified_projection_triggers: BTreeMap<String, String>,
    own_row_triggers: BTreeMap<String, String>,
) -> Authorizer<'_> {
    conn.flush_prepared_statement_cache();
    conn.authorizer(Some(move |context: AuthContext<'_>| {
        let mut accesses = accesses.lock();
        match context.action {
            AuthAction::Read { table_name, column_name } => {
                // SQLite's no-column read (for example unqualified count(*))
                // reports the FROM item's optional database qualifier, not
                // its resolved database. None is main only because the
                // same-transaction preflight excluded every other schema's
                // objects before this observer was installed. Never infer
                // main merely from a matching table name in the main schema.
                let unqualified_main = context.database_name.is_none()
                    && column_name.is_empty() && main_objects.contains(table_name);
                if context.database_name != Some("main") && !unqualified_main {
                    accesses.refusal = Some("transition accessed a non-main database");
                    return Authorization::Deny;
                }
                if execution_projection(table_name)
                    && !context
                        .accessor
                        .is_some_and(|accessor| verified_projection_triggers.contains_key(accessor))
                {
                    accesses.refusal = Some("transition directly accessed a local execution projection");
                    return Authorization::Deny;
                }
                // NEW/OLD column references belong to this exact changed row,
                // not a semantic read of every unrelated row in its table.
                let verified_trigger_own_table = context.accessor.is_some_and(|accessor| {
                    verified_projection_triggers
                        .get(accessor)
                        .is_some_and(|target| target == table_name)
                });
                if !verified_trigger_own_table {
                    accesses.reads.insert(table_name.to_owned());
                    if context.accessor.is_some_and(|accessor|
                        own_row_triggers.get(accessor).is_none_or(|own| own != table_name))
                    {
                        accesses.indirect_reads.insert(table_name.to_owned());
                    }
                }
            }
            AuthAction::Insert { table_name }
            | AuthAction::Delete { table_name }
            | AuthAction::Update { table_name, .. } => {
                if context.database_name != Some("main") {
                    accesses.refusal = Some("transition accessed a non-main database");
                    return Authorization::Deny;
                }
                if execution_projection(table_name)
                    && !context
                        .accessor
                        .is_some_and(|accessor| verified_projection_triggers.contains_key(accessor))
                {
                    accesses.refusal = Some("transition directly accessed a local execution projection");
                    return Authorization::Deny;
                }
                accesses.writes.insert(table_name.to_owned());
            }
            AuthAction::Select | AuthAction::Function { .. } | AuthAction::Recursive => {}
            // FTS checks this read-only main-database counter while updating
            // its derived index. No argument does not make other PRAGMAs
            // read-only (for example optimize or incremental_vacuum).
            AuthAction::Pragma { pragma_name, pragma_value: None }
                if pragma_name.eq_ignore_ascii_case("data_version")
                    && context.database_name == Some("main") => {}
            // Row transitions cannot describe DDL, attachments, connection
            // changes or an escape from their enclosing transaction/savepoint.
            // Do not let a newly created table disappear into the projection
            // exception below. Schema comparison also catches an unobserved DDL.
            _ => {
                accesses.refusal = Some("transition attempted non-row SQL");
                return Authorization::Deny;
            }
        }
        Authorization::Allow
    }));
    Authorizer(conn)
}

/// Unambiguous cell framing, without allocating an owned SQL value. The caller
/// explicitly substitutes the local-sequence marker for logical read ranges;
/// actual sequence-only writes are still seen by the physical preupdate hook.
fn hash_cell(hasher: &mut blake3::Hasher, value: ValueRef<'_>) {
    match value {
        ValueRef::Null => { hasher.update(&[0]); }
        ValueRef::Integer(value) => {
            hasher.update(&[1]);
            hasher.update(&value.to_le_bytes());
        }
        ValueRef::Real(value) => {
            hasher.update(&[2]);
            hasher.update(&value.to_bits().to_le_bytes());
        }
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            hasher.update(&[if matches!(value, ValueRef::Text(_)) { 3 } else { 4 }]);
            hasher.update(&(bytes.len() as u64).to_le_bytes());
            hasher.update(bytes);
        }
    }
}

fn hash_query(
    conn: &Connection,
    sql: &str,
    hasher: &mut blake3::Hasher,
) -> Result<(), ShenkoError> {
    let mut stmt = conn.prepare(sql).map_err(storage_error)?;
    let columns = stmt.column_count();
    hasher.update(&(columns as u64).to_le_bytes());
    let mut rows = stmt.query([]).map_err(storage_error)?;
    while let Some(row) = rows.next().map_err(storage_error)? {
        hasher.update(&[1]);
        for index in 0..columns {
            hash_cell(hasher, row.get_ref(index).map_err(storage_error)?);
        }
    }
    hasher.update(&[0]);
    Ok(())
}

/// The digest of the range this transition actually froze: the whole table
/// unless the table's sealed witness carries a typed read scope.
fn read_range_digest(
    conn: &Connection, table: &Table, scope: Option<&ReadScope>,
) -> Result<Digest, ShenkoError> {
    #[cfg(feature = "test-support")]
    if scope.is_some() { crate::test_support::scoped_read_hook(&table.name); }
    match scope {
        Some(scope) => range_digest_scoped(conn, table, scope),
        None => range_digest(conn, table),
    }
}

/// Freeze every declared typed read scope on a read snapshot that holds no
/// installation permit, store writer lock or Node transaction. The caller
/// proves inside the write transaction that no other connection committed
/// since (`read_data_version`), so these digests still describe its snapshot.
fn scoped_read_ranges(
    conn: &Connection, scopes: &BTreeMap<String, ReadScope>,
) -> Result<BTreeMap<String, Digest>, ShenkoError> {
    if scopes.is_empty() { return Ok(BTreeMap::new()); }
    let tables = layouts(conn)?;
    let mut ranges = BTreeMap::new();
    for (name, scope) in scopes {
        let table = tables.get(name).ok_or_else(|| invalid(format!("read scope names unknown table {name}")))?;
        ranges.insert(name.clone(), read_range_digest(conn, table, Some(scope))?);
    }
    Ok(ranges)
}

/// SQLite bumps `data_version` for a connection whenever another connection
/// commits. Comparing the reader's value before and after acquiring the write
/// transaction proves the read snapshot and the write snapshot are identical.
fn read_data_version(conn: &Connection) -> Result<i64, ShenkoError> {
    conn.query_row("PRAGMA data_version", [], |row| row.get(0)).map_err(storage_error)
}

/// Compared on the *same writer connection*, inside each IMMEDIATE transaction.
/// External commits move data_version; writes through this connection move
/// total_changes. Track schema_version too: same-connection DDL need not change
/// any rows. A difference only says that somebody wrote.
#[derive(PartialEq)]
struct S1SealWitness { data_version: i64, total_changes: u64, schema_version: i64 }

impl S1SealWitness {
    fn read(conn: &Connection) -> Result<Self, ShenkoError> {
        Ok(Self {
            data_version: read_data_version(conn)?,
            total_changes: conn.total_changes(),
            schema_version: conn.query_row("PRAGMA schema_version", [], |r| r.get(0)).map_err(storage_error)?,
        })
    }
}

/// Stream the range of one typed scope. The predicate is a closed constant of
/// this module, never caller text, and the scope must name its own table.
fn range_digest_scoped(
    conn: &Connection, table: &Table, scope: &ReadScope,
) -> Result<Digest, ShenkoError> {
    if scope.table() != table.name {
        return Err(invalid("read scope names another table"));
    }
    match scope {
        ReadScope::InboxAuthorityBound { agent_id } => stream_range(conn, table, Some((
            "inbox-authority-bound-v1",
            INBOX_AUTHORITY_BOUND_PREDICATE,
            vec![
                Value::Text(agent_id.to_string()),
                Value::Text("commit-authority".to_owned()),
                Value::Text("authority.bound".to_owned()),
            ],
        ))),
        ReadScope::DisposedInbox { event_ids } => stream_range(conn, table, Some((
            "disposed-inbox-v1", "WHERE \"event_id\" IN (SELECT value FROM json_each(?1))",
            vec![Value::Text(serde_json::to_string(event_ids)?)],
        ))),
        ReadScope::HistoryEnd { session_id, seq } => stream_range(conn, table, Some((
            "history-end-v1", "WHERE \"session_id\"=?1 AND \"seq\"=?2",
            vec![Value::Text(session_id.to_string()), Value::Integer(*seq)],
        ))),
        ReadScope::StepIntents { step_id } => stream_range(conn, table, Some((
            "step-intents-v1", "WHERE \"step_id\"=?1", vec![Value::Text(step_id.to_string())],
        ))),
        ReadScope::ModelResultStream { stream_id } => stream_range(conn, table, Some((
            "model-result-stream-v1", "WHERE \"stream_id\"=?1", vec![Value::Text(stream_id.clone())],
        ))),
        ReadScope::ModelResultUnit { stream_id, step_no } => stream_range(conn, table, Some((
            "model-result-unit-v1", "WHERE \"stream_id\"=?1 AND \"seq\"=?2",
            vec![Value::Text(stream_id.clone()), Value::Integer(*step_no)],
        ))),
        ReadScope::DisposedChildDialogue { message_ids } => stream_range(conn, table, Some((
            "disposed-child-dialogue-v1", "WHERE \"message_id\" IN (SELECT value FROM json_each(?1))",
            vec![Value::Text(serde_json::to_string(message_ids)?)],
        ))),
        ReadScope::CommittedStep { step_id } => stream_range(conn, table, Some((
            "committed-step-v1", "WHERE \"step_id\"=?1", vec![Value::Text(step_id.to_string())],
        ))),
        ReadScope::StagedInputs { step_id } => stream_range(conn, table, Some((
            "staged-inputs-v1", "WHERE \"step_id\"=?1", vec![Value::Text(step_id.to_string())],
        ))),
        ReadScope::StepInputRetirement { step_id } => stream_range(conn, table, Some((
            "step-input-retirement-v1", "WHERE \"step_id\"=?1", vec![Value::Text(step_id.to_string())],
        ))),
        ReadScope::DisposedEvents { event_ids } => stream_range(conn, table, Some((
            "disposed-events-v1", "WHERE \"event_id\" IN (SELECT value FROM json_each(?1))",
            vec![Value::Text(serde_json::to_string(event_ids)?)],
        ))),
    }
}

/// Stream the complete logical range without retaining its historical cells.
/// Local materialization sequence numbers use the same projection as Image.
/// This remains a whole-table dependency, including empty ranges and absence.
fn range_digest(conn: &Connection, table: &Table) -> Result<Digest, ShenkoError> {
    stream_range(conn, table, None)
}

/// Closed predicate of the `inbox_events` authority fence scope. The scope
/// binds its parameter values into the digest domain; the predicate itself
/// matches the `inbox_authority_bound` expression index.
const INBOX_AUTHORITY_BOUND_PREDICATE: &str =
    "WHERE \"agent_id\" IS ?1 AND \"source\" IS ?2 \
     AND json_extract(\"data\",'$.payload.kind') IS ?3";

/// Canonical SQL of one read range. The key is the table's primary key, so
/// ordering by it alone is the same total order as ordering by every column.
/// Keeping the redundant trailing columns forced a temp B-tree over large
/// `data` values on scoped ranges; the primary-key order matches the table and
/// expression indexes instead and hashes the identical row sequence.
fn read_range_sql(table: &Table, predicate: Option<&str>) -> String {
    let columns = table.columns.iter().map(|column| quoted(column)).collect::<Vec<_>>();
    let order = table.key.iter().copied()
        .map(|index| format!("{} COLLATE BINARY", columns[index]))
        .collect::<Vec<_>>().join(",");
    let mut sql = format!("SELECT {} FROM main.{}", columns.join(","), quoted(&table.name));
    if let Some(predicate) = predicate {
        sql.push(' ');
        sql.push_str(predicate);
    }
    sql.push_str(" ORDER BY ");
    sql.push_str(&order);
    sql
}

/// Stream one logical read range into a domain-separated digest. A scoped range
/// adds its typed tag and bound parameter values to the digest domain, so a
/// predicate-defined witness can never equal or be substituted for a
/// whole-table witness or another subject's empty scope.
fn stream_range(
    conn: &Connection, table: &Table,
    scope: Option<(&str, &str, Vec<Value>)>,
) -> Result<Digest, ShenkoError> {
    let columns = table.columns.iter().map(|column| quoted(column)).collect::<Vec<_>>();
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shenko-canonical-read-range-v2\0");
    hasher.update(table.schema_digest.0.as_bytes());
    if let Some((tag, _, values)) = &scope {
        hasher.update(b"shenko-canonical-read-scope\0");
        hasher.update(tag.as_bytes());
        hasher.update(b"\0");
        hasher.update(&(values.len() as u64).to_le_bytes());
        for value in values {
            hash_cell(&mut hasher, ValueRef::from(value));
        }
    }
    hasher.update(&(columns.len() as u64).to_le_bytes());
    let sql = read_range_sql(table, scope.as_ref().map(|(_, predicate, _)| *predicate));
    let mut statement = conn.prepare(&sql).map_err(storage_error)?;
    let mut rows = match &scope {
        Some((_, _, values)) => statement.query(params_from_iter(values.iter())).map_err(storage_error)?,
        None => statement.query([]).map_err(storage_error)?,
    };
    while let Some(row) = rows.next().map_err(storage_error)? {
        hasher.update(&[1]);
        for index in 0..columns.len() {
            if table.local_sequence == Some(index) { hasher.update(&[5]); }
            else { hash_cell(&mut hasher, row.get_ref(index).map_err(storage_error)?); }
        }
    }
    hasher.update(&[0]);
    Ok(Digest(format!("blake3:{}", hasher.finalize().to_hex())))
}

/// Source-local structural guard, not a replicated physical-layout identity.
/// Include every existing schema, its version and objects (including unkeyed,
/// virtual/shadow and local tables) so new/disappearing tables or DDL are never
/// silently treated as a derived projection. The callback itself denies
/// ATTACH/DETACH and non-main factual accesses before they can escape rollback.
fn schema_fingerprint(conn: &Connection) -> Result<blake3::Hash, ShenkoError> {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shenko-canonical-schema-guard-v1\0");
    hash_query(conn, "SELECT seq,name,file FROM pragma_database_list ORDER BY name COLLATE BINARY", &mut hasher)?;
    let mut stmt = conn.prepare("SELECT name FROM pragma_database_list ORDER BY name COLLATE BINARY")
        .map_err(storage_error)?;
    let names = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(storage_error)?;
    drop(stmt);
    for name in names {
        hash_cell(&mut hasher, ValueRef::Text(name.as_bytes()));
        hash_query(conn, &format!("PRAGMA {}.schema_version", quoted(&name)), &mut hasher)?;
        hash_query(conn, &format!("SELECT type,name,tbl_name,rootpage,sql FROM {}.sqlite_schema ORDER BY type COLLATE BINARY,name COLLATE BINARY", quoted(&name)), &mut hasher)?;
    }
    Ok(hasher.finalize())
}

fn projection_tables(conn: &Connection) -> Result<BTreeSet<String>, ShenkoError> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_table_list WHERE schema='main' AND
        (type!='table' OR name LIKE 'sqlite_%' OR name IN ('context_execution_clock','context_execution_revisions'))")
        .map_err(storage_error)?;
    let names = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(storage_error)?
        .collect::<rusqlite::Result<BTreeSet<_>>>().map_err(storage_error)?;
    Ok(names)
}

/// A no-column SQLITE_READ can omit its resolved database name. Freeze an
/// unambiguous namespace before observation: main may contain facts, while
/// temp/attached databases must have no schema objects at all. ATTACH/DDL stay
/// denied during evaluation, and the independent schema fingerprint checks
/// the same boundary again before and after rollback.
fn require_main_factual_schema(conn: &Connection) -> Result<(), ShenkoError> {
    let mut stmt = conn.prepare("SELECT name FROM pragma_database_list WHERE name!='main'")
        .map_err(storage_error)?;
    let names = stmt.query_map([], |row| row.get::<_, String>(0)).map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(storage_error)?;
    drop(stmt);
    for name in names {
        let has_objects: bool = conn.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {}.sqlite_schema)", quoted(&name)),
            [], |row| row.get(0),
        ).map_err(storage_error)?;
        if has_objects {
            return Err(conflict("capture requires no non-main schema objects"));
        }
    }
    Ok(())
}

fn charge_row_copy(remaining: &mut usize, values: &[Cell]) -> Result<(), ShenkoError> {
    for value in values {
        charge_image(remaining, std::mem::size_of::<Cell>())?;
        charge_image(remaining, match value {
            Cell::Text(text) => text.len(),
            Cell::Blob(bytes) => bytes.len(),
            _ => 0,
        })?;
    }
    Ok(())
}

fn row_changes(
    before: &Image,
    mut after: Image,
    remaining: &mut usize,
) -> Result<Vec<Change>, ShenkoError> {
    let mut changes = Vec::new();
    for (key, old) in &before.rows {
        let new = after.rows.remove(key);
        if new.as_ref() == Some(old) { continue; }
        reserve_change(&mut changes, remaining)?;
        charge_image(remaining, key.len())?;
        charge_row_copy(remaining, old)?;
        changes.push(Change { key: key.clone(), before: Some(old.clone()), after: new });
    }
    // Move already charged postimages into inserts rather than copying them.
    for (key, new) in after.rows {
        reserve_change(&mut changes, remaining)?;
        changes.push(Change { key, before: None, after: Some(new) });
    }
    Ok(changes)
}

fn reserve_change(changes: &mut Vec<Change>, remaining: &mut usize) -> Result<(), ShenkoError> {
    if changes.len() == changes.capacity() {
        let capacity = changes.capacity().max(1).checked_mul(2)
            .ok_or_else(|| ShenkoError::conflict(ROW_CAPTURE_REFUSAL))?;
        let bytes = capacity.checked_mul(std::mem::size_of::<Change>())
            .ok_or_else(|| ShenkoError::conflict(ROW_CAPTURE_REFUSAL))?;
        // Charge the entire new allocation before reserving. The old buffer's
        // earlier charge stays consumed, also accounting for a copying grow.
        charge_image(remaining, bytes)?;
        changes.try_reserve_exact(capacity - changes.len())
            .map_err(|error| invalid(format!("cannot allocate row changes: {error}")))?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum NativeReads<'a> {
    Direct { creator: &'a SubjectStep, selectors: &'a [NativeReadSelector] },
    Ancestry(&'a [NativeReadSelector]),
}

fn input_digest(
    step: &SubjectStep,
    head: &SubjectBranchHead,
    next: EntityId,
) -> Result<Digest, ShenkoError> {
    Ok(Digest::blake3(&serde_json::to_vec(
        &serde_json::json!({"step":step,"head":head,"next":next}),
    )?))
}

struct CaptureMode<'a> {
    summarize_reads: bool,
    scopes: &'a BTreeMap<String, ReadScope>,
    /// Scoped read-range digests already computed on a read snapshot before
    /// the installation permit was acquired. The caller proves the write
    /// transaction still sees that snapshot (see `read_data_version`), so
    /// these digests describe the frozen preimages without rereading the
    /// table under the permit.
    precomputed_ranges: &'a BTreeMap<String, Digest>,
    direct_task: Option<&'a TaskRecord>,
    native_reads: Option<NativeReads<'a>>,
}

impl Store {
    /// Only the direct-root native readers with an independently verified S1
    /// birth/claim/E1 proof may use this witness. The callback still checks the
    /// full subject binding; the typed reader must verify the creator exactly.
    pub(crate) fn capture_direct_native_transition<T>(
        &self, tx: &Transaction<'_>, input: RowTransitionInput<'_>,
        task: &TaskRecord, creator: &SubjectStep, selectors: &[NativeReadSelector],
        evaluate: impl FnOnce(CommitRef, chrono::DateTime<chrono::Utc>)
            -> Result<(Vec<UpdatedEntity>, T), ShenkoError>,
    ) -> Result<(RowTransition, T), ShenkoError> {
        let empty = BTreeMap::new();
        let no_ranges = BTreeMap::new();
        self.capture_row_transition_inner(
            tx,
            input,
            CaptureMode {
                summarize_reads: false,
                scopes: &empty,
                precomputed_ranges: &no_ranges,
                direct_task: Some(task),
                native_reads: Some(NativeReads::Direct { creator, selectors }),
            },
            evaluate,
        )
    }

    /// General native execution keeps its full bounded owner chain and all
    /// authoring-step reads. This is a separate format from the direct S1
    /// birth/claim/E1 proof and does not grant a receiver execution permission.
    pub(crate) fn capture_native_ancestry_transition<T>(
        &self, tx: &Transaction<'_>, input: RowTransitionInput<'_>, selectors: &[NativeReadSelector],
        evaluate: impl FnOnce(CommitRef, chrono::DateTime<chrono::Utc>)
            -> Result<(Vec<UpdatedEntity>, T), ShenkoError>,
    ) -> Result<(RowTransition, T), ShenkoError> {
        let empty = BTreeMap::new();
        let no_ranges = BTreeMap::new();
        self.capture_row_transition_inner(
            tx,
            input,
            CaptureMode {
                summarize_reads: false,
                scopes: &empty,
                precomputed_ranges: &no_ranges,
                direct_task: None,
                native_reads: Some(NativeReads::Ancestry(selectors)),
            },
            evaluate,
        )
    }

    /// S1 v2 freezes the same conservative complete read ranges as streamed
    /// digests. Only physically touched rows become retained write witnesses.
    #[cfg(test)]
    fn capture_row_transition_with_ranges<T>(
        &self, tx: &Transaction<'_>, input: RowTransitionInput<'_>,
        evaluate: impl FnOnce(CommitRef, chrono::DateTime<chrono::Utc>)
            -> Result<(Vec<UpdatedEntity>, T), ShenkoError>,
    ) -> Result<(RowTransition, T), ShenkoError> {
        let empty = BTreeMap::new();
        let no_ranges = BTreeMap::new();
        self.capture_row_transition_inner(
            tx,
            input,
            CaptureMode {
                summarize_reads: true,
                scopes: &empty,
                precomputed_ranges: &no_ranges,
                direct_task: None,
                native_reads: None,
            },
            evaluate,
        )
    }

    /// S1 with explicitly declared typed read scopes. A scope narrows only the
    /// named table's frozen range to the predicate its own body read and
    /// upgrades the sealed transition to `SCOPED_READ_RANGE_SCHEMA`; any table
    /// without a declaration keeps the ordinary whole-table range. Scoped
    /// read-range digests computed on an earlier read snapshot whose currency
    /// the caller verified inside this write transaction are reused; tables
    /// without a precomputed digest are read here.
    pub(crate) fn capture_row_transition_with_scopes_and_ranges<T>(
        &self, tx: &Transaction<'_>, input: RowTransitionInput<'_>,
        scopes: &BTreeMap<String, ReadScope>,
        precomputed_ranges: &BTreeMap<String, Digest>,
        evaluate: impl FnOnce(CommitRef, chrono::DateTime<chrono::Utc>)
            -> Result<(Vec<UpdatedEntity>, T), ShenkoError>,
    ) -> Result<(RowTransition, T), ShenkoError> {
        self.capture_row_transition_inner(
            tx,
            input,
            CaptureMode {
                summarize_reads: true,
                scopes,
                precomputed_ranges,
                direct_task: None,
                native_reads: None,
            },
            evaluate,
        )
    }

    /// Evaluate exactly once in a rollback savepoint. No provider call belongs
    /// in this callback; generated IDs/time and the real write bytes are frozen.
    fn capture_row_transition_inner<T>(
        &self, tx: &Transaction<'_>, input: RowTransitionInput<'_>,
        mode: CaptureMode<'_>,
        evaluate: impl FnOnce(CommitRef, chrono::DateTime<chrono::Utc>)
            -> Result<(Vec<UpdatedEntity>, T), ShenkoError>,
    ) -> Result<(RowTransition, T), ShenkoError> {
        let CaptureMode {
            summarize_reads,
            scopes,
            precomputed_ranges,
            direct_task,
            native_reads,
        } = mode;
        if !scopes.is_empty() && !summarize_reads {
            return Err(invalid("read scopes require range-summarized capture"));
        }
        for (name, scope) in scopes {
            if scope.table() != name {
                return Err(invalid("read scope names another table"));
            }
        }
        let direct_creator = match native_reads {
            Some(NativeReads::Direct { creator, .. }) => Some(creator),
            _ => None,
        };
        let selectors = match native_reads {
            Some(NativeReads::Direct { selectors, .. } | NativeReads::Ancestry(selectors)) => selectors,
            None => &[][..],
        };
        let selected = selectors.iter().map(|selector| (selector.table_name(), selector)).collect::<BTreeMap<_, _>>();
        if selected.len() != selectors.len() {
            return Err(invalid("repeated native selector table"));
        }
        let _phase = crate::timing::Phase::bound("capture.rows", crate::timing::Binding {
            subject_id: Some(input.head.agent_id), action_id: Some(input.action_id),
            ..Default::default()
        });
        let _schema = crate::timing::Phase::new("capture.schema");
        // Authorizer installation cannot observe an already active cursor.
        if tx.is_busy() { return Err(conflict("capture began with an active SQLite statement")); }
        require_main_factual_schema(tx)?;
        let verified_projection_triggers = verified_projection_triggers(tx)?;
        let own_row_triggers = own_row_triggers(tx, scopes)?;
        let tables = layouts(tx)?;
        let projections = projection_tables(tx)?;
        let main_objects = tables.keys().chain(projections.iter()).cloned().collect();
        let schema = schema_fingerprint(tx)?;
        drop(_schema);
        let result_commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(tx)?);
        let created_at = chrono::Utc::now();
        tx.execute_batch("SAVEPOINT canonical_row_evaluation").map_err(storage_error)?;
        let accesses = Arc::new(Mutex::new(Accesses::default()));
        let physical = physical::Observer::start(tx, tables.clone(), projections.clone(), true);
        let observation = observe(
            tx,
            Arc::clone(&accesses),
            main_objects,
            verified_projection_triggers,
            own_row_triggers,
        );
        let evaluated = crate::timing::measure("capture.evaluate", || evaluate(result_commit, created_at));
        drop(observation);
        let mut physical = physical.finish();
        let accesses = std::mem::take(&mut *accesses.lock());
        let captured = crate::timing::measure("capture.postimages", || -> Result<_, ShenkoError> {
            if let Some(refusal) = accesses.refusal { return Err(conflict(refusal)); }
            let (updated, result) = evaluated?;
            if schema_fingerprint(tx)? != schema {
                return Err(conflict("transition changed a schema or table layout"));
            }
            if let Some(error) = physical.refusal.take() { return Err(error); }
            if direct_creator.is_some() && accesses.indirect_reads.contains("subject_steps") {
                return Err(conflict("direct native subject witness cannot narrow a trigger or view read"));
            }
            if selected.keys().any(|table| accesses.indirect_reads.contains(*table)) {
                return Err(conflict("direct native operation witness cannot narrow a trigger or view read"));
            }
            if scopes.keys().any(|table| accesses.indirect_reads.contains(table)) {
                return Err(conflict("scoped read witness cannot narrow a trigger or view read"));
            }
            // Actual writes are independently observed at execution time,
            // including a cached statement or an observer removed by a helper.
            // Unrelated retained tables are never scanned to discover writes.
            for name in &physical.tables {
                if (!projections.contains(name) || execution_projection(name)) && !accesses.writes.contains(name) {
                    return Err(conflict(format!("unobserved transition write to {name}")));
                }
            }
            let mut remaining = physical.remaining;
            let mut after = BTreeMap::new();
            let mut range_after = BTreeMap::new();
            for name in accesses.reads.union(&accesses.writes) {
                if local_table(name) {
                    // `cognition_stamp_counter` is maintained by the row
                    // triggers on every admitted write: its read+write
                    // authorizations are trigger-internal and re-derived
                    // locally on every store. Any other node-local table the
                    // transition itself touched is a portability dependency
                    // (a direct write is refused earlier by the physical
                    // observer).
                    if name == "cognition_stamp_counter" {
                        continue;
                    }
                    return Err(conflict(format!("transition depended on node-local table {name}")));
                }
                let Some(table) = tables.get(name) else {
                    if projections.contains(name) { continue; }
                    return Err(conflict(format!("transition touched unknown table {name}")));
                };
                if table.key.is_empty() { return Err(conflict(format!("transition touched unkeyed table {name}"))); }
                let full_witness = !summarize_reads && accesses.reads.contains(name)
                    && !(name == "tasks" && direct_task.is_some())
                    && !(name == "subject_steps" && direct_creator.is_some())
                    && !selected.contains_key(name.as_str());
                let postimage = if let Some(creator) = direct_creator.filter(|_| name == "subject_steps") {
                    if accesses.writes.contains(name) || physical.tables.contains(name) {
                        return Err(invalid("direct native action may not write subject steps"));
                    }
                    subject_step_image(tx, table, creator.step_id, &mut remaining)?
                } else if let Some(selector) = selected.get(name.as_str()) {
                    let image = selector.image(tx, table, &mut remaining)?;
                    // A trigger cannot hide an out-of-predicate write. Direct
                    // arm only inserts its named rows; direct T2 only reads
                    // them, so a deleted or omitted physical key is invalid.
                    if physical.rows.get(name).is_some_and(|rows|
                        rows.keys().any(|key| !image.rows.contains_key(key)))
                    {
                        return Err(invalid("native write escaped its read selector"));
                    }
                    image
                } else if !full_witness {
                    // A range that no row write touched is the same before and
                    // after, so it is hashed once, with the preimages.
                    if summarize_reads && accesses.reads.contains(name) && physical.tables.contains(name) {
                        range_after.insert(name.clone(), read_range_digest(tx, table, scopes.get(name))?);
                    }
                    image_for_keys_with_budget(tx, table,
                        physical.rows.get(name).into_iter().flat_map(|rows| rows.values())
                            .map(|row| row.key_values.as_slice()), &mut remaining)?
                } else { image_with_budget(tx, table, &mut remaining)? };
                after.insert(name.clone(), postimage);
            }
            Ok((updated, result, after, range_after, accesses, remaining))
        });
        // Even a refused/failed evaluation is rolled back before returning.
        tx.execute_batch("ROLLBACK TO canonical_row_evaluation; RELEASE canonical_row_evaluation")
            .map_err(storage_error)?;
        let (updated, result, after, mut range_after, accesses, mut remaining) = captured?;
        // FTS rollback closes its own incremental reader. An application-owned
        // cursor must not escape the one captured evaluation either.
        if tx.is_busy() { return Err(conflict("capture ended with an active SQLite statement")); }
        if schema_fingerprint(tx)? != schema {
            return Err(invalid("rollback did not restore the captured schema"));
        }
        let _preimages = crate::timing::Phase::new("capture.preimages");
        let mut transitions = Vec::new();
        for (name, after) in after {
            let complete_read = accesses.reads.contains(&name)
                && !(name == "tasks" && direct_task.is_some())
                && !(name == "subject_steps" && direct_creator.is_some())
                && !selected.contains_key(name.as_str());
            let full_witness = !summarize_reads && complete_read;
            let creator = direct_creator.filter(|_| name == "subject_steps");
            let read_selector = selected.get(name.as_str()).map(|selector| (*selector).clone());
            let mut original = if let Some(creator) = creator {
                subject_step_image(tx, &tables[&name], creator.step_id, &mut remaining)?
            } else if let Some(selector) = &read_selector {
                selector.image(tx, &tables[&name], &mut remaining)?
            } else if !full_witness {
                Image { table: tables[&name].clone(), rows: physical.rows.remove(&name)
                    .unwrap_or_default().into_iter().filter_map(|(key, row)| row.before.map(|row| (key, row))).collect() }
            } else { image_with_budget(tx, &tables[&name], &mut remaining)? };
            let changes = row_changes(&original, after, &mut remaining)?;
            if summarize_reads || (!complete_read && creator.is_none() && read_selector.is_none()) {
                original.rows.retain(|key, _| changes.iter().any(|change| &change.key == key));
            }
            let read_range = if summarize_reads && complete_read {
                let scope = scopes.get(&name);
                let before = match (scope, precomputed_ranges.get(&name)) {
                    (Some(_), Some(digest)) => digest.clone(),
                    _ => read_range_digest(tx, &tables[&name], scope)?,
                };
                let after = match range_after.remove(&name) {
                    Some(after) => after,
                    None if !physical.tables.contains(&name) => before.clone(),
                    None => return Err(invalid("missing captured post-range")),
                };
                Some(RangeImage {
                    before,
                    after,
                    scope: scope.cloned(),
                })
            } else { None };
            transitions.push(TableTransition { complete_read, read_range, read_selector, before: original, changes });
        }
        if let Some(task) = direct_task {
            let table = transitions.iter().find(|table| table.before.table.name == "tasks")
                .ok_or_else(|| invalid("direct capture omitted its target task"))?;
            crate::native_facts::validate_task_read(table, task)?;
        }
        drop(_preimages);
        let object_roots = self.transition_object_roots(&transitions);
        let missing = crate::timing::measure("capture.closure", || self.missing_from_closure(&object_roots));
        if !missing.is_empty() {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: missing.len() });
        }
        let scope_schema = transitions.iter()
            .filter_map(|table| table.read_range.as_ref()?.scope.as_ref())
            .map(|scope| scope.schema().max(SCOPED_READ_RANGE_SCHEMA)).max();
        let transition = RowTransition {
            schema_version: if matches!(native_reads, Some(NativeReads::Ancestry(_))) { NATIVE_ANCESTRY_READ_SCHEMA }
                else if selected.contains_key("subject_branch_heads") { NATIVE_DIRECT_COMPLETION_READ_SCHEMA }
                else if !selectors.is_empty() { NATIVE_OPERATION_READ_SCHEMA }
                else if direct_creator.is_some() { NATIVE_SUBJECT_READ_SCHEMA }
                else if let Some(schema) = scope_schema { schema }
                else if summarize_reads { 2 } else { 1 },
            action_id: input.action_id, input_digest: input.input_digest,
            source_ledger_id: self.ledger.ledger_id(), original_head: input.head.clone(),
            result_commit, created_at, updated, object_roots, tables: transitions,
        };
        transition.validate_capture_shape()?;
        transition.validate_native_read_selectors(selectors)?;
        if let Some(creator) = direct_creator {
            crate::native_facts::validate_subject_read(&transition, creator)?;
        }
        Ok((transition, result))
    }

    /// What S1 reads of the tables that other writers append to meanwhile.
    fn step_read_scopes(
        &self, conn: &Connection, step: &SubjectStep, head: &SubjectBranchHead,
    ) -> Result<BTreeMap<String, ReadScope>, ShenkoError> {
        let decision = step.decision_ref.as_ref().ok_or_else(|| conflict("missing S1 decision"))?;
        let decision: shenko_types::subject::StepDecision =
            serde_json::from_slice(&self.cas.read_object(&decision.digest)?)?;
        let mut message_ids: Vec<_> = decision.event_dispositions.iter()
            .filter(|disposed| disposed.disposition != shenko_types::subject::Disposition::Deferred)
            .map(|disposed| disposed.event_id).collect();
        message_ids.sort();
        let mut event_ids: Vec<_> = decision.event_dispositions.iter().map(|disposed| disposed.event_id).collect();
        event_ids.sort();
        let session_id = EntityId(head.branch_id.0);
        let seq = conn.query_row("SELECT COALESCE(MAX(seq),0) FROM session_events WHERE session_id=?1",
            [session_id.to_string()], |row| row.get(0)).map_err(storage_error)?;
        let stream_id = crate::content_stream::model_result_stream(head.agent_id, &head.branch_id.0.to_string());
        let step_no = i64::try_from(step.step_no).map_err(invalid)?;
        Ok([
            ReadScope::DisposedInbox { event_ids: event_ids.clone() },
            ReadScope::HistoryEnd { session_id, seq },
            ReadScope::StepIntents { step_id: step.step_id },
            ReadScope::ModelResultStream { stream_id: stream_id.clone() },
            ReadScope::ModelResultUnit { stream_id, step_no },
            ReadScope::DisposedChildDialogue { message_ids },
            ReadScope::CommittedStep { step_id: step.step_id },
            ReadScope::StagedInputs { step_id: step.step_id },
            ReadScope::StepInputRetirement { step_id: step.step_id },
            ReadScope::DisposedEvents { event_ids },
        ].into_iter().map(|scope| (scope.table().to_owned(), scope)).collect())
    }

    /// The next position in a branch history for a writer other than S1.
    /// A prepared step may already be chosen, and its rows keep their frozen
    /// positions, so this one comes after them.
    pub(crate) fn next_free_session_seq(&self, conn: &Connection, session_id: EntityId) -> Result<i64, ShenkoError> {
        let next = crate::raw_session::next_session_seq(conn, session_id)?;
        let head: Option<String> = conn.query_row("SELECT data FROM subject_branch_heads WHERE branch_id=?1",
            [session_id.to_string()], |row| row.get(0)).optional().map_err(storage_error)?;
        let Some(head) = head else { return Ok(next) };
        let head: SubjectBranchHead = serde_json::from_str(&head)?;
        let prepared: Option<String> = conn.query_row(
            "SELECT transition_ref FROM control_prepared_transitions WHERE action_id=?1",
            [crate::store::step_commit_action(&head).to_string()], |row| row.get(0)).optional().map_err(storage_error)?;
        let Some(prepared) = prepared else { return Ok(next) };
        let transition = self.read_step_transition(&serde_json::from_str(&prepared)?)?;
        let Some(history) = transition.tables.iter().find(|table| table.before.table.name == "session_events") else {
            return Ok(next);
        };
        let column = history.before.table.columns.iter().position(|name| name == "seq")
            .ok_or_else(|| invalid("history rows have no position"))?;
        let reserved = history.changes.iter().filter_map(|change| match change.after.as_ref()?.get(column)? {
            Cell::Integer(seq) => Some(*seq),
            _ => None,
        }).max();
        reserved.map_or(Ok(next), |last| last.checked_add(1).map(|free| free.max(next))
            .ok_or_else(|| conflict("raw history sequence exhausted")))
    }

    /// Open the separate read-only connection that freezes scoped read ranges.
    /// It must name this Store's ledger: a path alias can point at another
    /// (isomorphic) database while the writer connection keeps its original
    /// file, and that database's `data_version` would never witness this
    /// ledger's commits, sealing foreign range digests into this ledger.
    fn open_scoped_reader(&self) -> Result<Connection, ShenkoError> {
        let reader = self.open_reader().map_err(storage_error)?;
        let ledger_id: String = reader.query_row(
            "SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |r| r.get(0),
        ).map_err(storage_error)?;
        if ledger_id != self.ledger.ledger_id().to_string() {
            return Err(ShenkoError::conflict("scoped read reader ledger identity changed"));
        }
        Ok(reader)
    }

    pub(crate) fn prepare_step_transition(
        &self,
        step: &SubjectStep,
        head: &SubjectBranchHead,
        next: EntityId,
        mut position: AdmissionPosition,
    ) -> Result<(PreparedTransition, bool), ShenkoError> {
        position.aliases.sort();
        position.aliases.dedup();
        position.reads.sort();
        position.reads.dedup();
        let action_id = EntityId::derived("commit-admission-action-v1", position.key.as_bytes());
        let _phase = crate::timing::Phase::bound("subject.prepare_s1", crate::timing::Binding {
            subject_id: Some(head.agent_id), action_id: Some(action_id), ..Default::default()
        });
        let input_digest = input_digest(step, head, next)?;
        // Retry reads the already frozen plan; no new time, UUID, sequence or
        // snapshot identity is substituted after a chosen-but-unapplied crash.
        if let Some(prepared) = self.prepared_transition(action_id, &input_digest)? {
            return Ok((prepared, false));
        }
        let predecessor_ref = self.prepare_step_commit_predecessor_for_admission(
            head,
            &position.expected_steps,
        )?;
        // The scoped read ranges are read-only work over the largest tables.
        // Freeze them on a
        // read-only snapshot before acquiring the installation permit, the
        // Node reservation and the store writer transaction, so a cold read
        // never holds the permit the runtime observation heartbeat needs. The
        // `data_version` witness proves inside the write transaction that no
        // other connection committed since the snapshot; otherwise retry with
        // a fresh snapshot (after a few attempts, compute under the write
        // transaction as before rather than spin under concurrent writers).
        // Databases that cannot share a second connection (`:memory:`, an
        // empty path, non-WAL journals — same condition as `Store::read_view`)
        // compute the ranges inside the write transaction instead.
        let path = self.db_path.as_os_str();
        let prefetch = self.capabilities.wal_mode && !path.is_empty() && path != ":memory:";
        // A writer that races sealing invalidates the candidate, even on a
        // single-connection Store. Never publish a stale prepared result.
        let attempts = 4u32;
        enum Capture {
            Retry,
            Existing(Box<PreparedTransition>),
            Frozen(Box<RowTransition>, S1SealWitness),
        }
        for attempt in 1..=attempts {
            let prefetched = if prefetch {
                let mut reader = self.open_scoped_reader()?;
                let snapshot = reader.transaction().map_err(storage_error)?;
                if let Some(prepared) = prepared_transition_at(&snapshot, action_id, &input_digest)? {
                    return Ok((prepared, false));
                }
                let witness = read_data_version(&snapshot)?;
                let scopes = self.step_read_scopes(&snapshot, step, head)?;
                let ranges = scoped_read_ranges(&snapshot, &scopes)?;
                drop(snapshot);
                Some((reader, scopes, ranges, witness))
            } else {
                None
            };
            let mut authority = self.reserve_authority()?.with_read_conditions(
                position.expected_tasks.clone(),
                position.expected_steps.clone(),
            );
            // Read-set or ledger changes invalidate the unchosen plan.
            let capture = authority.with_mutation(&self.ledger, || -> Result<Capture, ShenkoError> {
                let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
                authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
                let stale = match prefetched.as_ref() {
                    Some((reader, _, _, witness)) => read_data_version(reader)? != *witness,
                    None => true,
                };
                if prefetch && stale && attempt < attempts { return Ok(Capture::Retry); }
                if let Some(prepared) = prepared_transition_at(&tx, action_id, &input_digest)? { return Ok(Capture::Existing(Box::new(prepared))); }
                // A stale snapshot on the final attempt recomputes its scopes
                // and ranges inside this write transaction (the pre-snapshot
                // fast path stays the normal case).
                let (scopes, ranges) = match prefetched.as_ref() {
                    Some((_, scopes, ranges, _)) if !stale => (scopes.clone(), ranges.clone()),
                    _ => (self.step_read_scopes(&tx, step, head)?, BTreeMap::new()),
                };
                let (transition, ()) = self.capture_row_transition_with_scopes_and_ranges(&tx, RowTransitionInput {
                    action_id, input_digest: input_digest.clone(), head,
                }, &scopes, &ranges, |commit, _| {
                    let receipt = self.apply_step_commit_tx(&tx, step, head, next, commit)?;
                    Ok((receipt.updated, ()))
                })?;
                transition.validate_result(step, head, next)?;
                // The evaluation has been rolled back to its savepoint. Capture
                // both kinds of writer on this exact connection before dropping
                // BEGIN IMMEDIATE: data_version witnesses external commits;
                // total_changes witnesses our own shared writer connection.
                let witness = S1SealWitness::read(&tx)?;
                tx.rollback().map_err(storage_error)?;
                Ok(Capture::Frozen(Box::new(transition), witness))
            }, |error| matches!(error, ShenkoError::Storage(_)))?;
            let (transition, witness) = match capture {
                Capture::Retry => continue,
                Capture::Existing(prepared) => return Ok((*prepared, false)),
                Capture::Frozen(transition, witness) => (transition, witness),
            };
            let result_commit = transition.result_commit;
            // No Store mutex, transaction, Node reservation or installation
            // permit spans the seals; only the shared CAS publication lease
            // survives. Resume in the original lock order, with full checks.
            let (transition_ref, payload_ref) = authority.seal_unordered_s1(&self.ledger, || {
                self.cas.seal_action(CODEC, transition.schema_version, &sealed_image_bytes(transition.as_ref())?, |transition_ref| Ok(serde_json::to_vec(&serde_json::json!({
                    "schema_version":1,"kind":"store.control_admission","head":head,
                    "source_ledger_id":self.ledger.ledger_id(),"predecessor_ref":predecessor_ref,
                    "expected_tasks":position.expected_tasks,"snapshot_tasks":position.snapshot_tasks,
                    "expected_steps":position.expected_steps,
                    "action":{"kind":"subject.step_commit","step":step,"expected_head":head,
                        "next_step_id":next,"transition_ref":transition_ref},
                }))?))
            })?;
            let outcome = authority.with_mutation(&self.ledger, || -> Result<Option<(PreparedTransition, bool)>, ShenkoError> {
                let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
                authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
                if let Some(prepared) = prepared_transition_at(&tx, action_id, &input_digest)? { return Ok(Some((prepared, false))); }
                let now = S1SealWitness::read(&tx)?;
                if now != witness {
                    // Somebody wrote while the plan was sealed. On a slow disk
                    // somebody always does, so only what the plan was computed
                    // from decides: the rows and ranges its application checks
                    // again, and the commit number it was given.
                    let mut still = now.schema_version == witness.schema_version
                        && self.ledger.allocate_seq(&tx)? == result_commit.seq;
                    if still {
                        still = match transition.check_predecessor(&tx) {
                            Ok(_) => true,
                            Err(ShenkoError::Conflict(_)) => false,
                            Err(error) => return Err(error),
                        };
                    }
                    if !still {
                        tracing::warn!(attempt,
                            "sealed step transition lost what it was computed from; planning the same step again");
                        return Ok(None);
                    }
                }
                let admission = CommitAdmission { schema_version:1, subject_id:head.agent_id, branch_id:head.branch_id.clone(),
                    conflict_key:position.key.clone(), conflict_aliases:position.aliases.clone(), required_unconsumed:position.reads.clone(),
                    action_id, expected_parent:Some(head.committed_at), expected_head_revision:Some(head.record_revision),
                    controller_epoch:head.controller_epoch, software_generation:head.software_generation.clone(),
                    operation_id:None, attempt_id:None, payload_ref };
                tx.execute("INSERT INTO control_prepared_transitions(action_id,input_digest,admission,result_commit,transition_ref) VALUES(?1,?2,?3,?4,?5)",
                    params![action_id.to_string(),input_digest.0,serde_json::to_string(&admission)?,serde_json::to_string(&result_commit)?,serde_json::to_string(&transition_ref)?])
                    .map_err(storage_error)?;
                // 仅本次新建的准备有清理资格。任何同位置重入（包括另一进程恢复）
                // 必须先撤销资格，再提交原计划。旧版本的准备默认无此资格。
                tx.execute("INSERT INTO control_step_first_orders(action_id,payload_digest) VALUES(?1,?2)
                    ON CONFLICT(action_id) DO UPDATE SET payload_digest=excluded.payload_digest",
                    params![action_id.to_string(), admission.payload_ref.digest.0]).map_err(storage_error)?;
                // This is a durable reservation of the source result coordinate,
                // not an S1 success. The later physical materialization is another
                // local receipt; foreign ledgers never mint a replacement result.
                self.record_subject_commit(&tx, result_commit, 1)?;
                crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)?;
                Ok(Some((PreparedTransition { admission, transition_ref }, true)))
            }, |error| matches!(error, ShenkoError::Storage(_)))?;
            match outcome {
                Some(prepared) => return Ok(prepared),
                None => continue,
            }
        }
        Err(s1_snapshot_conflict())
    }

    pub(crate) fn prepared_transition(
        &self,
        action: EntityId,
        input: &Digest,
    ) -> Result<Option<PreparedTransition>, ShenkoError> {
        prepared_transition_at(&self.ledger.conn.lock(), action, input)
    }

    /// Resume after a source sealed S1/native T1/dispatch/T2 but before it learned
    /// whether consensus chose it. Call before activating the new runtime
    /// epoch. Only exact source predecessors qualify; stale plans stay facts.
    /// Preparing the original descriptor either learns its old grant or orders
    /// that same descriptor. It never regenerates a decision or sends an effect.
    /// 读取描述符、切换计划及申请排序前检查取消，已取得保留的计划必须完成原有结算。
    /// 读取期间持有连接，检查方只能读取取消状态，不能重入 Store。
    pub fn resume_prepared_step_commits(
        &self,
        subject: EntityId,
        mut checkpoint: impl FnMut() -> anyhow::Result<()>,
    ) -> anyhow::Result<crate::PreparedStepRecovery> {
        if self.ledger.authority.activated() {
            return Err(shenko_types::authority::authority_fenced(
                "prepared recovery requires a new Store incarnation before runtime activation",
            )
            .into());
        }
        let descriptors: Vec<String> = {
            let conn = self.ledger.conn.lock();
            let mut statement = conn
                .prepare(UNAPPLIED_PREPARATIONS)
                .map_err(storage_error)?;
            let mut descriptors = Vec::new();
            for row in statement.query_map([], |row| row.get(0)).map_err(storage_error)? {
                descriptors.push(row.map_err(storage_error)?);
                checkpoint()?;
            }
            descriptors
        };
        tracing::debug!(descriptors = descriptors.len(), "prepared recovery descriptors read");
        let mut recovery = crate::PreparedStepRecovery::default();
        for raw in descriptors {
            checkpoint()?;
            let admission: CommitAdmission = serde_json::from_str(&raw)?;
            if admission.subject_id != subject || self.control_admission_applied_here(&admission)? {
                continue;
            }
            let envelope: serde_json::Value =
                serde_json::from_slice(&self.cas.read_object(&admission.payload_ref.digest)?)?;
            let head: SubjectBranchHead = serde_json::from_value(envelope["head"].clone())?;
            if envelope["source_ledger_id"] != serde_json::to_value(self.ledger.ledger_id())? {
                continue;
            }
            let reference: ObjectRef =
                serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
            let kind = envelope["action"]["kind"].as_str();
            let current = {
                let conn = self.ledger.conn.lock();
                let (live, _) = crate::store::read_subject(&conn, subject)?;
                let follows_head = (matches!(kind, Some("native.complete" | "native.finish" | "native.interrupt_wait"))
                    && crate::native_transition::allows_head_progress(&reference))
                    || (kind == Some("native.dispatch")
                        && crate::dispatch_transition::allows_head_progress(&reference))
                    || (kind == Some("native.arm")
                        && crate::arming_transition::allows_head_progress(&reference))
                    || (kind == Some("native.claim")
                        && crate::claim_transition::allows_head_progress(&reference));
                if follows_head {
                    follows_prepared_head(&conn, &head, &live)?
                } else {
                    serde_json::to_value(live)? == serde_json::to_value(&head)?
                }
            };
            if !current { continue; }
            self.verify_admission_objects(&admission.payload_ref)?;
            checkpoint()?;
            if kind == Some("subject.step_commit") {
                self.mark_step_reorder(&admission)?;
            }
            let Some(reservation) = self
                .order_sealed_admission(admission.clone(), Vec::new(), Vec::new())?
            else {
                recovery.superseded += 1;
                continue;
            };
            let reservation = reservation.prepared_recovery();
            let grant = reservation.grant().cloned();
            let result = match kind {
                Some("native.claim") => self
                    .apply_claim_transition(
                        &reference,
                        &reservation,
                        crate::claim_transition::ClaimApplyMode::Prepared,
                    )
                    .map(|_| ()),
                Some("subject.step_commit") => {
                    let step: SubjectStep =
                        serde_json::from_value(envelope["action"]["step"].clone())?;
                    let next: EntityId =
                        serde_json::from_value(envelope["action"]["next_step_id"].clone())?;
                    self.apply_step_transition(&reference, &step, &head, next, &reservation, false)
                        .map(|_| ())
                }
                Some("native.complete" | "native.finish" | "native.interrupt_wait") => self
                    .apply_native_transition(
                        &reference,
                        &reservation,
                        crate::native_transition::NativeApplyMode::Prepared,
                    )
                    .map(|_| ()),
                Some("native.arm") => self
                    .apply_arm_transition(
                        &reference,
                        &reservation,
                        crate::arming_transition::ArmApplyMode::Prepared,
                    )
                    .map(|_| ()),
                Some("native.dispatch") => self
                    .apply_dispatch_transition(
                        &reference,
                        &reservation,
                        crate::dispatch_transition::DispatchApplyMode::Prepared,
                    )
                    .map(|_| ()),
                _ => Err(invalid("unsupported prepared control action")),
            };
            drop(reservation);
            match result {
                Ok(_) => recovery.applied += 1,
                Err(error)
                    if !shenko_types::authority::is_authority_fenced(&error)
                        && matches!(
                            error,
                            ShenkoError::Conflict(_)
                                | ShenkoError::NotFound(_)
                                | ShenkoError::ResnapshotRequired { .. }
                        ) =>
                {
                    self.retain_prepared_step_debt(&admission, grant.as_ref(), &error.to_string())?;
                    recovery.unresolved.push(crate::PreparedStepDebt {
                        action_id: admission.action_id,
                        grant_id: grant.map(|grant| grant.grant_id),
                    });
                }
                Err(error) => return Err(error.into()),
            }
        }
        Ok(recovery)
    }

    /// Finish the step commit this head already prepared, if there is one.
    ///
    /// A failure between a durable preparation and its answer (a locked Node,
    /// a timeout) leaves the original plan holding the successor position. The
    /// decision made again from the same result has other bytes, so it can only
    /// be refused there. The same Store therefore continues the original plan,
    /// exactly as [`Self::resume_prepared_step_commits`] does for a new one.
    ///
    /// `Ok(true)` means that the head moved and must be loaded again;
    /// `Ok(false)` leaves the position free for a new plan.
    pub fn finish_prepared_step_commit(&self, head: &SubjectBranchHead) -> Result<bool, ShenkoError> {
        let action = crate::store::step_commit_action(head);
        let raw: Option<String> = self.ledger.conn.lock().query_row(
            "SELECT admission FROM control_prepared_transitions WHERE action_id=?1",
            [action.to_string()], |row| row.get(0),
        ).optional().map_err(storage_error)?;
        let Some(raw) = raw else { return Ok(false) };
        let admission: CommitAdmission = serde_json::from_str(&raw)?;
        let envelope: serde_json::Value =
            serde_json::from_slice(&self.cas.read_object(&admission.payload_ref.digest)?)?;
        if admission.action_id != action
            || envelope["action"]["kind"] != "subject.step_commit"
            || envelope["source_ledger_id"] != serde_json::to_value(self.ledger.ledger_id())?
            || envelope["head"] != serde_json::to_value(head)?
        {
            return Err(conflict("the prepared step belongs to another head"));
        }
        let step: SubjectStep = serde_json::from_value(envelope["action"]["step"].clone())?;
        let next: EntityId = serde_json::from_value(envelope["action"]["next_step_id"].clone())?;
        let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
        self.verify_admission_objects(&admission.payload_ref)
            .map_err(|error| ShenkoError::other(error.to_string()))?;
        self.mark_step_reorder(&admission)?;
        let Some(authority) = self.order_sealed_admission(
            admission,
            serde_json::from_value(envelope["expected_tasks"].clone())?,
            serde_json::from_value(envelope["expected_steps"].clone())?,
        )? else { return Ok(false) };
        self.apply_step_transition(&reference, &step, head, next, &authority, false)?;
        tracing::info!(action_id = %action, step_no = step.step_no,
            "finished the step commit prepared before the last failure");
        Ok(true)
    }

    pub(crate) fn verify_transition_objects(
        &self,
        transition: &RowTransition,
    ) -> Result<(), ShenkoError> {
        transition.validate_capture_shape()?;
        let _phase = crate::timing::Phase::new("materialize.closure");
        let roots = self.transition_object_roots(&transition.tables);
        let missing = self.missing_from_closure(&roots);
        if !missing.is_empty() {
            return Err(ShenkoError::ObjectClosureIncomplete {
                missing_count: missing.len(),
            });
        }
        Ok(())
    }

    fn transition_object_roots(&self, tables: &[TableTransition]) -> Vec<ObjectRef> {
        self.cognition_text_object_roots(tables.iter().flat_map(|transition| {
            let table = &transition.before.table;
            transition.before.rows.values().chain(
                transition
                    .changes
                    .iter()
                    .filter_map(|change| change.after.as_ref()),
            ).flat_map(move |cells| {
                table.columns.iter().zip(cells).filter_map(move |(name, cell)| match cell {
                    Cell::Text(text) => Some((table.name.as_str(), name.as_str(), text.as_str())),
                    _ => None,
                })
            })
        })).0
    }

    pub(crate) fn read_step_transition(
        &self,
        reference: &ObjectRef,
    ) -> Result<RowTransition, ShenkoError> {
        if reference.codec.name != CODEC
            || !STEP_TRANSITION_SCHEMAS.contains(&reference.codec.major)
            || reference.media_type != "application/json"
            || reference.bytes > MAX_IMAGE_BYTES as u64
        {
            return Err(invalid("unsupported transition type or size"));
        }
        let bytes = self.cas.read_object(&reference.digest)?;
        if bytes.len() as u64 != reference.bytes || Digest::blake3(&bytes) != reference.digest {
            return Err(invalid("transition bytes differ"));
        }
        let transition: RowTransition = serde_json::from_slice(&bytes)?;
        if transition.schema_version != reference.codec.major {
            return Err(invalid("row capture schema differs from its typed codec"));
        }
        transition.validate_capture_shape()?;
        self.verify_transition_objects(&transition)?;
        Ok(transition)
    }

    pub(crate) fn apply_step_transition(
        &self,
        reference: &ObjectRef,
        step: &SubjectStep,
        head: &SubjectBranchHead,
        next: EntityId,
        authority: &AuthorityReservation,
        learned: bool,
    ) -> Result<CommitReceipt, ShenkoError> {
        let admission = authority
            .admission()
            .ok_or_else(|| invalid("materialization has no reserved admission"))?;
        let _phase = crate::timing::Phase::bound("subject.apply_s1", crate::timing::Binding {
            subject_id: Some(admission.subject_id), action_id: Some(admission.action_id),
            ..Default::default()
        });
        let transition = self.read_step_transition(reference)?;
        if !STEP_TRANSITION_SCHEMAS.contains(&transition.schema_version)
            || transition.action_id != admission.action_id
            || transition.input_digest != input_digest(step, head, next)?
            || serde_json::to_value(&transition.original_head)? != serde_json::to_value(head)?
            || transition.source_ledger_id != transition.result_commit.ledger_id
            || admission.subject_id != head.agent_id
            || admission.branch_id != head.branch_id
            || admission.expected_parent != Some(head.committed_at)
            || admission.expected_head_revision != Some(head.record_revision)
            || admission.controller_epoch != head.controller_epoch
            || admission.software_generation != head.software_generation
            || admission.operation_id.is_some()
            || admission.attempt_id.is_some()
        {
            return Err(invalid("transition is not the admitted S1/result identity"));
        }
        transition.validate_result(step, head, next)?;
        authority.with_mutation(&self.ledger,
            || {
                let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn)
                    .map_err(storage_error)?;
                if learned {
                    authority.check_materialization(&tx)?;
                } else {
                    authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
                }
                if admission_materialized(&tx, admission)? {
                    return Err(conflict("transition already materialized"));
                }
                let sequence = self.ledger.allocate_seq(&tx)?;
                let local_commit = CommitRef::new(self.ledger.ledger_id(), sequence);
                transition.apply_rows(&tx, sequence)?;
                authority.record_canonical_admission(
                    &tx,
                    local_commit,
                    transition.result_commit,
                    reference,
                    transition.created_at,
                )?;
                tx.execute("DELETE FROM control_step_first_orders WHERE action_id=?1",
                    [admission.action_id.to_string()]).map_err(storage_error)?;
                self.record_subject_commit(&tx, local_commit, transition.updated.len() as i64)?;
                crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)?;
                authority.materialized();
                Ok(self.subject_receipt(local_commit, transition.updated.clone()))
            },
            |error| matches!(error, ShenkoError::Storage(_)),
        )
    }

    // 与首次调用的清理互斥。若首次拒绝先删除行，旧调用方绝不能再拿副本提案。
    pub(crate) fn mark_step_reorder(&self, admission: &CommitAdmission) -> Result<(), ShenkoError> {
        self.ledger.with_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
            let present: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM control_prepared_transitions WHERE action_id=?1 AND admission=?2)",
                params![admission.action_id.to_string(), serde_json::to_string(admission)?], |row| row.get(0),
            ).map_err(storage_error)?;
            if !present { return Err(conflict("step preparation changed before ordering")); }
            tx.execute("DELETE FROM control_step_first_orders WHERE action_id=?1",
                [admission.action_id.to_string()]).map_err(storage_error)?;
            tx.commit().map_err(commit_error)
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }

    pub(crate) fn discard_unsubmitted_step(&self, admission: &CommitAdmission) -> Result<(), ShenkoError> {
        self.ledger.with_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
            if !admission_materialized(&tx, admission)? && tx.execute(
                "DELETE FROM control_step_first_orders WHERE action_id=?1 AND payload_digest=?2",
                params![admission.action_id.to_string(), admission.payload_ref.digest.0],
            ).map_err(storage_error)? == 1 {
                tx.execute("DELETE FROM control_prepared_transitions WHERE action_id=?1 AND admission=?2",
                    params![admission.action_id.to_string(), serde_json::to_string(admission)?]).map_err(storage_error)?;
            }
            tx.commit().map_err(commit_error)
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }

    /// Remove the preparation of an action the ordered log has refused for
    /// good. It was never chosen and nothing was applied or sent under it;
    /// keeping it would hold its action position against the next plan.
    pub(crate) fn discard_superseded_preparation(
        &self,
        admission: &CommitAdmission,
    ) -> Result<(), ShenkoError> {
        self.ledger.with_mutation(
            || {
                let mut conn =
                    crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
                tx.execute("DELETE FROM control_step_first_orders WHERE action_id=?1 AND payload_digest=?2",
                    params![admission.action_id.to_string(), admission.payload_ref.digest.0]).map_err(storage_error)?;
                tx.execute(
                    "DELETE FROM control_prepared_transitions WHERE action_id=?1 AND admission=?2",
                    params![admission.action_id.to_string(), serde_json::to_string(admission)?],
                )
                .map_err(storage_error)?;
                crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)
            },
            |error| matches!(error, ShenkoError::Storage(_)),
        )
    }

    /// Discard a local ungranted `control_prepared_transitions` row after
    /// `apply_step_transition` fails with a precondition conflict while no
    /// consensus grant exists (`authority.grant().is_none()`).
    ///
    /// A quorum-chosen grant (`authority.grant().is_some()`) is immutable at
    /// its `conflict_key` and must remain durable for recovery. When no grant
    /// was ordered (such as on a local availability branch) and materialization
    /// rolled back on a concurrent E1 change, clearing the exact unmaterialized
    /// `(action_id, input_digest)` row prevents a bounded retry from
    /// deadlocking on `"another transition already reserved this action position"`.
    pub(crate) fn discard_ungranted_prepared_step_transition(
        &self,
        admission: &CommitAdmission,
        step: &SubjectStep,
        head: &SubjectBranchHead,
        next: EntityId,
        authority: &AuthorityReservation,
    ) -> Result<(), ShenkoError> {
        if authority.grant().is_some() {
            return Ok(());
        }
        let expected_digest = input_digest(step, head, next)?;
        authority.with_mutation(
            &self.ledger,
            || {
                let mut conn =
                    crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
                let tx = crate::timing::immediate(&mut conn).map_err(storage_error)?;
                authority.check(&tx, self.capabilities.incarnation, Some(head.agent_id))?;
                if admission_materialized(&tx, admission)? {
                    return Ok(());
                }
                if tx.execute("DELETE FROM control_step_first_orders WHERE action_id=?1 AND payload_digest=?2",
                    params![admission.action_id.to_string(), admission.payload_ref.digest.0]).map_err(storage_error)? == 1
                {
                    tx.execute("DELETE FROM control_prepared_transitions WHERE action_id=?1 AND input_digest=?2 AND admission=?3",
                        params![admission.action_id.to_string(), expected_digest.0, serde_json::to_string(admission)?])
                        .map_err(storage_error)?;
                }
                crate::timing::measure("sqlite.commit", || tx.commit()).map_err(commit_error)?;
                Ok(())
            },
            |error| matches!(error, ShenkoError::Storage(_)),
        )
    }

    pub(crate) fn recover_step_transition(
        &self,
        grant: &CommitAuthorityGrant,
        reference: &ObjectRef,
        step: &SubjectStep,
        head: &SubjectBranchHead,
        next: EntityId,
    ) -> Result<CommitReceipt, ShenkoError> {
        let reservation =
            self.reserve_recovered_admission(grant.clone(), Vec::new(), Vec::new())?;
        self.apply_step_transition(reference, step, head, next, &reservation, true)
    }
}

/// Preparations stay after their action is applied, so most rows are history.
/// Both tables are matched through their action indexes: a restart must not
/// read the whole history from a cold disk to find the few open rows.
pub(crate) const UNAPPLIED_PREPARATIONS: &str = "SELECT admission FROM control_prepared_transitions WHERE rowid IN (
    SELECT p.rowid FROM control_prepared_transitions p WHERE NOT EXISTS(
        SELECT 1 FROM control_materializations m WHERE m.action_id=p.action_id)) ORDER BY rowid";

pub(crate) fn prepared_transition_at(
    conn: &Connection,
    action: EntityId,
    input: &Digest,
) -> Result<Option<PreparedTransition>, ShenkoError> {
    let row: Option<(String,String,String)> = conn.query_row(
        "SELECT input_digest,admission,transition_ref FROM control_prepared_transitions WHERE action_id=?1",
        [action.to_string()], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional().map_err(storage_error)?;
    row.map(|(original, admission, reference)| {
        if original != input.0 {
            return Err(conflict(
                "another transition already reserved this action position",
            ));
        }
        let admission: CommitAdmission = serde_json::from_str(&admission)?;
        if admission.action_id != action {
            return Err(conflict("stored prepared action identity differs"));
        }
        Ok(PreparedTransition {
            admission,
            transition_ref: serde_json::from_str(&reference)?,
        })
    })
    .transpose()
}

/// A child action does not consume the subject's step position, so a step that
/// commits, or an open step that is replaced, between its preparation and its
/// local apply does not refute it. The
/// recorded head still authenticates the original preparation, and the same
/// owner, branch, epoch, generation and mode are required; the action's other
/// reads and writes remain exact.
fn follows_prepared_head(
    conn: &Connection, original: &SubjectBranchHead, current: &SubjectBranchHead,
) -> Result<bool, ShenkoError> {
    if current.agent_id != original.agent_id || current.branch_id != original.branch_id
        || current.branch_origin != original.branch_origin || current.genesis_ref != original.genesis_ref
        || current.subject_root_task_id != original.subject_root_task_id
        || current.controller_epoch != original.controller_epoch
        || current.software_generation != original.software_generation
        || current.mode != original.mode || current.mode_reason_ref != original.mode_reason_ref
        || current.committed_step_no < original.committed_step_no
        || current.record_revision.0 < original.record_revision.0
    {
        return Ok(false);
    }
    if current.committed_step_no == original.committed_step_no {
        if current.committed_at != original.committed_at || current.committed_step_id != original.committed_step_id {
            return Ok(false);
        }
        // An unusable model result retires the open step and puts another one
        // at the same position. The committed step the action read is the same.
        return Ok(current.next_step_id == original.next_step_id
            || current.record_revision.0 > original.record_revision.0
                && crate::store::read_step(conn, &original.branch_id, original.next_step_id)?.is_some_and(|step|
                    step.state == SubjectStepState::Retired && step.step_no == original.committed_step_no + 1));
    }
    if current.record_revision.0 - original.record_revision.0 < current.committed_step_no - original.committed_step_no {
        return Ok(false);
    }
    let Some(step_id) = original.committed_step_id else {
        return Ok(original.committed_step_no == 0);
    };
    Ok(crate::store::read_step(conn, &original.branch_id, step_id)?.is_some_and(|step|
        step.step_id == step_id && step.branch_id == original.branch_id
            && step.step_no == original.committed_step_no && step.state == SubjectStepState::Committed
            && step.commit_ref == Some(original.committed_at)))
}

fn current_image(conn: &Connection, transition: &TableTransition, schema: u32) -> Result<Image, ShenkoError> {
    if let Some(selector) = &transition.read_selector {
        return selector.current_image(conn, &transition.before.table);
    }
    if transition.complete_read && transition.read_range.is_none() {
        return image(conn, &transition.before.table);
    }
    let mut remaining = MAX_CAPTURE_BYTES;
    if matches!(schema, NATIVE_SUBJECT_READ_SCHEMA | NATIVE_OPERATION_READ_SCHEMA | NATIVE_DIRECT_COMPLETION_READ_SCHEMA)
        && transition.before.table.name == "subject_steps" {
        return image_for_keys_with_budget(conn, &transition.before.table,
            transition.before.rows.values().map(Vec::as_slice), &mut remaining);
    }
    image_for_keys_with_budget(conn, &transition.before.table,
        transition.changes.iter().filter_map(|change|
            change.before.as_deref().or(change.after.as_deref())), &mut remaining)
}

fn subject_step_image(
    conn: &Connection, table: &Table, step_id: EntityId, remaining: &mut usize,
) -> Result<Image, ShenkoError> {
    let index = table.columns.iter().position(|name| name == "step_id")
        .ok_or_else(|| invalid("subject step witness has no identity column"))?;
    if table.key != [index] {
        return Err(invalid("subject step witness has an unsupported primary key"));
    }
    let mut key = vec![Cell::Null; table.columns.len()];
    key[index] = Cell::Text(step_id.to_string());
    image_for_keys_with_budget(conn, table, [key.as_slice()], remaining)
}

/// Read only named primary keys for partial witnesses. Unlike selecting the
/// whole table and filtering afterward, this work grows with the actual delta.
fn image_for_keys_with_budget<'a>(
    conn: &Connection, table: &Table, keys: impl IntoIterator<Item = &'a [Cell]>,
    remaining: &mut usize,
) -> Result<Image, ShenkoError> {
    let table_bytes = json_size(table, *remaining, ROW_CAPTURE_REFUSAL)?;
    charge_image(remaining, table_bytes)?;
    let condition = table.key.iter().enumerate().map(|(position, index)|
        format!("{} IS ?{}", quoted(&table.columns[*index]), position + 1)).collect::<Vec<_>>().join(" AND ");
    let columns = table.columns.iter().map(|column| quoted(column)).collect::<Vec<_>>().join(",");
    let mut statement = conn.prepare(&format!("SELECT {columns} FROM main.{} WHERE {condition}", quoted(&table.name)))
        .map_err(storage_error)?;
    let mut rows = BTreeMap::new();
    for key_cells in keys {
        let parameters = table.key.iter().map(|index| key_cells.get(*index)
            .ok_or_else(|| invalid("partial witness has an incomplete primary key"))?.sql(LedgerSeq(0)))
            .collect::<Result<Vec<_>, _>>()?;
        let mut query = statement.query(params_from_iter(parameters)).map_err(storage_error)?;
        let Some(row) = query.next().map_err(storage_error)? else { continue; };
        charge_image(remaining, 128)?;
        charge_image(remaining, table.columns.len().saturating_mul(std::mem::size_of::<Cell>()))?;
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
        if rows.insert(key, values).is_some() || query.next().map_err(storage_error)?.is_some() {
            return Err(invalid("partial witness does not name a unique primary key"));
        }
    }
    Ok(Image { table: table.clone(), rows })
}

fn apply_table(
    tx: &Transaction<'_>,
    transition: &TableTransition,
    sequence: LedgerSeq,
) -> Result<(), ShenkoError> {
    let table = &transition.before.table;
    let columns = table
        .columns
        .iter()
        .map(|column| quoted(column))
        .collect::<Vec<_>>()
        .join(",");
    let mut changed_keys = BTreeSet::new();
    for change in &transition.changes {
        if !changed_keys.insert(&change.key)
            || change.before == change.after
            || transition.before.rows.get(&change.key) != change.before.as_ref()
        {
            return Err(invalid("invalid row change preimage"));
        }
        for values in [&change.before, &change.after].into_iter().flatten() {
            if key(table, values).map_err(invalid)? != change.key
                || values.iter().enumerate().any(|(index, value)| {
                    matches!(value, Cell::LocalSequence) != (Some(index) == table.local_sequence)
                })
            {
                return Err(invalid("row change key or sequence projection differs"));
            }
        }
        let changed = if let Some(after) = &change.after {
            let values = after
                .iter()
                .map(|cell| cell.sql(sequence))
                .collect::<Result<Vec<_>, _>>()?;
            if change.before.is_none() {
                let placeholders = (1..=values.len())
                    .map(|index| format!("?{index}"))
                    .collect::<Vec<_>>()
                    .join(",");
                tx.execute(
                    &format!(
                        "INSERT INTO {} ({columns}) VALUES ({placeholders})",
                        quoted(&table.name)
                    ),
                    params_from_iter(values),
                )
                .map_err(storage_error)?
            } else {
                let assignments = table
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(index, column)| format!("{}=?{}", quoted(column), index + 1))
                    .collect::<Vec<_>>()
                    .join(",");
                let condition = table
                    .key
                    .iter()
                    .map(|&index| format!("{} IS ?{}", quoted(&table.columns[index]), index + 1))
                    .collect::<Vec<_>>()
                    .join(" AND ");
                tx.execute(
                    &format!(
                        "UPDATE {} SET {assignments} WHERE {condition}",
                        quoted(&table.name)
                    ),
                    params_from_iter(values),
                )
                .map_err(storage_error)?
            }
        } else {
            let before = change
                .before
                .as_ref()
                .ok_or_else(|| invalid("delete without preimage"))?;
            let values = table
                .key
                .iter()
                .map(|&index| before[index].sql(sequence))
                .collect::<Result<Vec<_>, _>>()?;
            let condition = table
                .key
                .iter()
                .enumerate()
                .map(|(parameter, &index)| {
                    format!("{} IS ?{}", quoted(&table.columns[index]), parameter + 1)
                })
                .collect::<Vec<_>>()
                .join(" AND ");
            tx.execute(
                &format!("DELETE FROM {} WHERE {condition}", quoted(&table.name)),
                params_from_iter(values),
            )
            .map_err(storage_error)?
        };
        if changed != 1 {
            return Err(invalid("row mutation did not affect exactly one identity"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;

    #[test]
    fn local_seeks_preserve_frozen_layouts_and_bound_the_inbox_read() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("upgrade.db"), dir.path().join("cas"))?;
        let conn = store.ledger.conn.lock();
        conn.execute_batch("DROP INDEX inbox_authority_bound; DROP INDEX inbox_channel_source; DROP INDEX operations_unresolved;
            DROP INDEX tasks_generation_yield; DROP INDEX tasks_active_model_child")?;
        let agent = EntityId::new();
        conn.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
            INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
            SELECT i,?1,'system_event','commit-authority',1,
              json_object('payload',json_object('kind',CASE WHEN i=37 THEN 'authority.bound'
                 ELSE 'authority.admission_applied' END)) FROM n", [agent.to_string()])?;
        let before = layouts(&conn)?;
        let scope = ReadScope::InboxAuthorityBound { agent_id: agent };
        let frozen = range_digest_scoped(&conn, &before["inbox_events"], &scope)?;
        let physical = schema_fingerprint(&conn)?;
        crate::migrations::run_migrations(&conn)?;
        assert_ne!(physical, schema_fingerprint(&conn)?);
        let after = layouts(&conn)?;
        for name in ["inbox_events", "operations", "tasks"] {
            assert_eq!(before[name], after[name]);
        }
        // Exercise the actual bound query. Scanning all 4096 sibling receipts
        // cannot finish within 2000 SQLite instructions, even on a hot cache.
        conn.progress_handler(2000, Some(|| true));
        let indexed = range_digest_scoped(&conn, &after["inbox_events"], &scope);
        conn.progress_handler(0, None::<fn() -> bool>);
        assert_eq!(frozen, indexed?);
        conn.execute_batch("DROP INDEX inbox_authority_bound;
            CREATE UNIQUE INDEX inbox_authority_bound ON inbox_events(event_id)")?;
        assert_ne!(before["inbox_events"], layouts(&conn)?["inbox_events"]);
        Ok(())
    }

    /// Capacity retains an exact diagnostic and never authorizes a second
    /// semantic evaluation or weaker noncanonical admission.
    #[test]
    fn the_capture_budget_refusal_is_recognizable_and_typed() {
        let mut remaining = 0usize;
        let Err(error) = charge_image(&mut remaining, 1) else {
            panic!("an exhausted capture budget must refuse the capture");
        };
        assert!(capture_budget_refusal(&error));
        assert!(matches!(error, ShenkoError::Conflict(_)));
        assert!(!capture_budget_refusal(&ShenkoError::conflict("another conflict")));
        assert!(!capture_budget_refusal(&ShenkoError::storage("disk damage")));
        assert!(capture_budget_refusal(&ShenkoError::conflict(IMAGE_CAPTURE_REFUSAL)));
        assert!(!capture_budget_refusal(&ShenkoError::conflict(format!("{ROW_CAPTURE_REFUSAL}: another cause"))));
        assert!(!capture_budget_refusal(&ShenkoError::storage(IMAGE_CAPTURE_REFUSAL)));
        let mut remaining = MAX_CAPTURE_BYTES;
        assert!(charge_image(&mut remaining, 1).is_ok());
    }

    /// Scoped `inbox_events` read witness (#266 / Decision 0011 §4):
    /// isolates sibling `authority.admission_applied` receipts and unrelated
    /// agents' bindings, strictly fences `authority.bound` for the scoped
    /// agent, keeps unscoped tables whole-table fenced on schema v2, upgrades
    /// scoped captures to `SCOPED_READ_RANGE_SCHEMA`, and rejects indirect
    /// view/trigger reads or mismatched codec/schema versions fail-closed.
    #[test]
    fn scoped_inbox_read_tolerates_sibling_admission_receipts_and_keeps_binding_fences() -> anyhow::Result<()> {
        use shenko_types::{ids::{BranchId, ControllerEpoch, RecordRevision, RuntimeGeneration},
            subject::{GenesisRef, SubjectMode}};
        fn insert(tx: &Transaction<'_>, agent: EntityId, id: EntityId, kind: &str) -> rusqlite::Result<()> {
            let event = serde_json::json!({"event_id": id, "kind": "system_event",
                "source": "commit-authority", "created_at": chrono::Utc::now(),
                "payload": {"kind": kind}}).to_string();
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
                VALUES(?1,?2,'system_event','commit-authority',0,?3)",
                params![id.to_string(), agent.to_string(), event])?;
            Ok(())
        }
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("read-scope.db"), directory.path().join("cas"))?;
        let agent = EntityId::new();
        let other_agent = EntityId::new();
        let head = SubjectBranchHead {
            branch_origin: None, agent_id: agent, branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(), controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id: store.ledger.ledger_id(), genesis_id: EntityId::new() },
            committed_step_no: 0, committed_step_id: None,
            committed_at: CommitRef::new(store.ledger.ledger_id(), LedgerSeq(0)),
            next_step_id: EntityId::new(), mode: SubjectMode::Active,
            mode_reason_ref: None, record_revision: RecordRevision(0),
        };
        let input = || RowTransitionInput {
            action_id: head.next_step_id, input_digest: Digest::blake3(b"scoped inbox range"), head: &head,
        };
        let scoped = || BTreeMap::from([("inbox_events".to_owned(),
            ReadScope::InboxAuthorityBound { agent_id: agent })]);
        let mut conn = store.ledger.conn.lock();
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Empty scoped ranges for two distinct agents must never collide.
            let tbl = layouts(&tx)?.remove("inbox_events").context("inbox_events table")?;
            let empty_a = read_range_digest(&tx, &tbl, Some(&ReadScope::InboxAuthorityBound { agent_id: agent }))?;
            let empty_b = read_range_digest(&tx, &tbl, Some(&ReadScope::InboxAuthorityBound { agent_id: other_agent }))?;
            let empty_full = read_range_digest(&tx, &tbl, None)?;
            assert_ne!(empty_a, empty_b, "empty scoped digests must bind their agent parameter");
            assert_ne!(empty_a, empty_full, "scoped digest must be domain-separated from whole-table digest");

            insert(&tx, agent, EntityId::new(), "authority.bound")?;
            insert(&tx, agent, EntityId::new(), "authority.admission_applied")?;
            let (transition, ()) = store.capture_row_transition_with_scopes_and_ranges(&tx, input(), &scoped(), &BTreeMap::new(), |_, _| {
                let observed: i64 = tx
                    .query_row("SELECT count(*) FROM inbox_events", [], |row| row.get(0))
                    .map_err(storage_error)?;
                assert_eq!(observed, 2);
                Ok((Vec::new(), ()))
            })?;
            assert_eq!(transition.schema_version, SCOPED_READ_RANGE_SCHEMA);
            let inbox = transition
                .tables
                .iter()
                .find(|table| table.before.table.name == "inbox_events")
                .context("the dialogue binding read remains a frozen dependency")?;
            assert!(inbox.complete_read);
            assert_eq!(
                inbox.read_range.as_ref().and_then(|range| range.scope.as_ref()),
                Some(&ReadScope::InboxAuthorityBound { agent_id: agent }),
            );
            assert!(inbox.before.rows.is_empty() && inbox.changes.is_empty());

            // Codec/schema version boundary: sealing under SCOPED_READ_RANGE_SCHEMA
            // round-trips cleanly, whereas claiming legacy v2 fails closed.
            let bytes = sealed_image_bytes(&transition)?;
            let sealed = store.cas.seal_object(&bytes, "application/json", "commit-authority", CODEC, transition.schema_version)?.object;
            assert_eq!(store.read_step_transition(&sealed)?.schema_version, SCOPED_READ_RANGE_SCHEMA);
            let mut mismatched_ref = sealed.clone();
            mismatched_ref.codec.major = 2;
            assert!(store.read_step_transition(&mismatched_ref).is_err(), "v2 codec must reject scoped transition");
            let mut downgraded = transition.clone();
            downgraded.schema_version = 2;
            assert!(downgraded.validate_capture_shape().is_err(), "schema v2 must reject scoped ranges");
            let mut wrong_agent_scope = transition.clone();
            for table in &mut wrong_agent_scope.tables {
                if table.before.table.name == "inbox_events"
                    && let Some(range) = table.read_range.as_mut()
                {
                    range.scope = Some(ReadScope::InboxAuthorityBound {
                        agent_id: other_agent,
                    });
                }
            }
            assert!(
                wrong_agent_scope.validate_capture_shape().is_err(),
                "receiver must reject a ReadScope bound to a different subject agent_id"
            );

            // A sibling canonical apply receipt and another agent's binding stay outside scope.
            insert(&tx, agent, EntityId::new(), "authority.admission_applied")?;
            insert(&tx, other_agent, EntityId::new(), "authority.bound")?;
            transition.apply_rows(&tx, transition.result_commit.seq)?;
            // A newly committed binding for the scoped agent still fences the step.
            insert(&tx, agent, EntityId::new(), "authority.bound")?;
            assert!(
                matches!(transition.apply_rows(&tx, transition.result_commit.seq), Err(ShenkoError::Conflict(_))),
                "a new authority.bound row fences the same frozen step",
            );

            // Wrong table scope must be rejected upfront.
            let wrong_table = BTreeMap::from([("tasks".to_owned(), ReadScope::InboxAuthorityBound { agent_id: agent })]);
            assert!(store.capture_row_transition_with_scopes_and_ranges(&tx, input(), &wrong_table, &BTreeMap::new(), |_, _| Ok((Vec::new(), ()))).is_err());
        }
        {
            // Indirect view read on a scoped table must be rejected (Decision 0011 §4 invariant 3).
            conn.execute_batch("CREATE VIEW scoped_inbox_view AS SELECT event_id FROM inbox_events;")?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let indirect = store.capture_row_transition_with_scopes_and_ranges(&tx, input(), &scoped(), &BTreeMap::new(), |_, _| {
                let _count: i64 = tx.query_row("SELECT count(*) FROM scoped_inbox_view", [], |r| r.get(0))
                    .map_err(storage_error)?;
                Ok((Vec::new(), ()))
            });
            assert!(matches!(indirect, Err(ShenkoError::Conflict(_))), "view read on scoped table must be refused");
            drop(tx);
            conn.execute_batch("DROP VIEW scoped_inbox_view;")?;
        }
        {
            // Without the declaration the same receipt keeps fencing the step on schema v2.
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (unscoped, ()) = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                let observed: i64 = tx
                    .query_row("SELECT count(*) FROM inbox_events", [], |row| row.get(0))
                    .map_err(storage_error)?;
                assert_eq!(observed, 0);
                Ok((Vec::new(), ()))
            })?;
            assert_eq!(unscoped.schema_version, 2);
            let inbox = unscoped.tables.iter()
                .find(|table| table.before.table.name == "inbox_events")
                .context("the ordinary inbox read stays a complete range")?;
            assert!(inbox.read_range.as_ref().is_some_and(|range| range.scope.is_none()));
            insert(&tx, agent, EntityId::new(), "authority.admission_applied")?;
            assert!(
                matches!(unscoped.apply_rows(&tx, unscoped.result_commit.seq), Err(ShenkoError::Conflict(_))),
                "an undeclared table keeps its whole-table range",
            );
        }
        Ok(())
    }

    /// The `inbox_events` authority fence and the attention queue cursor must
    /// not scan the subject's whole inbox history: the expression index
    /// answers the scope predicate and `inbox_agent_rowid` answers MAX(rowid).
    /// The key-only ORDER BY hashes the same row sequence as the legacy
    /// all-column order, so persisted sealed transitions stay valid.
    #[test]
    fn inbox_authority_scope_uses_index_and_keeps_digest_order() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("shenko.db"), directory.path().join("cas"))?;
        let agent = EntityId::new();
        let mut conn = store.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let pad = "x".repeat(256);
        let mut bound = 0usize;
        for index in 0..2000u32 {
            let id = EntityId::new();
            let (kind, source, data) = if index % 400 == 0 {
                bound += 1;
                ("system_event", "commit-authority", serde_json::json!({"event_id": id, "kind": "system_event", "source": "commit-authority", "payload": {"kind": "authority.bound", "seq": index, "pad": pad}}).to_string())
            } else if index % 3 == 0 {
                ("system_event", "commit-authority", serde_json::json!({"event_id": id, "kind": "system_event", "source": "commit-authority", "payload": {"kind": "authority.admission_applied", "seq": index, "pad": pad}}).to_string())
            } else {
                ("message", "channel", serde_json::json!({"event_id": id, "kind": "message", "source": "channel", "payload": {"text": pad}}).to_string())
            };
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at) VALUES(?1,?2,?3,?4,0,?5,'2026-12-29 01:00:00')",
                params![id.to_string(), agent.to_string(), kind, source, data])?;
        }
        let table = layouts(&tx)?.remove("inbox_events").context("inbox_events table")?;
        let column_count = table.columns.len();
        let sql = read_range_sql(&table, Some(INBOX_AUTHORITY_BOUND_PREDICATE));
        let plan = tx.prepare(&format!("EXPLAIN QUERY PLAN {sql}"))?
            .query_map(params![agent.to_string(), "commit-authority", "authority.bound"], |row| row.get::<_, String>(3))?
            .collect::<rusqlite::Result<Vec<_>>>()?.join(" | ");
        assert!(plan.contains("inbox_authority_bound"), "plan must use the expression index: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "key-only order needs no temp B-tree: {plan}");
        let columns = table.columns.iter().map(|column| quoted(column)).collect::<Vec<_>>().join(",");
        let legacy_order = table.key.iter().copied()
            .chain((0..column_count).filter(|index| !table.key.contains(index)))
            .map(|index| format!("{} COLLATE BINARY", quoted(&table.columns[index])))
            .collect::<Vec<_>>().join(",");
        let legacy = format!("SELECT {columns} FROM main.inbox_events WHERE \"agent_id\" IS ?1 AND \"source\" IS ?2 AND json_extract(\"data\",'$.payload.kind') IS ?3 ORDER BY {legacy_order}");
        let values = params![agent.to_string(), "commit-authority", "authority.bound"];
        let read = |sql: &str| -> anyhow::Result<Vec<Vec<rusqlite::types::Value>>> {
            Ok(tx.prepare(sql)?.query_map(values, |row| {
                (0..column_count).map(|i| row.get::<_, rusqlite::types::Value>(i)).collect::<rusqlite::Result<Vec<_>>>()
            })?.collect::<rusqlite::Result<_>>()?)
        };
        let new_rows = read(&sql)?;
        let legacy_rows = read(&legacy)?;
        assert_eq!(new_rows, legacy_rows, "key-only order hashes the identical row sequence");
        assert_eq!(new_rows.len(), bound);
        let cursor_plan: String = tx.query_row("EXPLAIN QUERY PLAN SELECT COALESCE(MAX(rowid),0) FROM inbox_events WHERE agent_id=?1",
            [agent.to_string()], |row| row.get(3))?;
        assert!(cursor_plan.contains("inbox_agent_rowid"), "attention cursor must seek the rowid index: {cursor_plan}");
        Ok(())
    }

    /// The history of earlier steps neither costs a step commit anything nor
    /// fences it; the rows of the step itself still do.
    #[test]
    fn a_step_commit_depends_on_its_own_rows_and_not_on_earlier_steps() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("step-scope.db"), directory.path().join("cas"))?;
        let (step, earlier, event, other) = (EntityId::new(), EntityId::new(), EntityId::new(), EntityId::new());
        let mut conn = store.ledger.conn.lock();
        conn.execute_batch("PRAGMA foreign_keys=OFF")?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let add = |step: EntityId, event: EntityId, state: &str| -> anyhow::Result<()> {
            tx.execute("INSERT OR REPLACE INTO subject_steps(step_id,branch_id,step_no,state,data,updated_commit_seq) VALUES(?1,'b',1,?2,'{}',1)",
                params![step.to_string(), state])?;
            tx.execute("INSERT OR REPLACE INTO subject_raw_inputs VALUES(?1,?2,?3,'s',1,1)",
                params![step.to_string(), event.to_string(), state])?;
            tx.execute("INSERT OR REPLACE INTO subject_input_retirements VALUES(?1,'b',?2,1,'age')",
                params![step.to_string(), state])?;
            tx.execute("INSERT OR REPLACE INTO subject_event_dispositions VALUES('b',?1,?2,?3,1)",
                params![event.to_string(), step.to_string(), format!("\"{state}\"")])?;
            // Every start of the subject leaves one binding behind.
            for (id, source, kind) in [(event, "napcat", state), (EntityId::new(), "commit-authority", "authority.bound")] {
                tx.execute("INSERT OR REPLACE INTO inbox_events(event_id,agent_id,kind,source,consumed,data) VALUES(?1,'a','system_event',?2,0,?3)",
                    params![id.to_string(), source, serde_json::json!({"payload": {"kind": kind}}).to_string()])?;
            }
            Ok(())
        };
        add(step, event, "planned")?;
        let tables = layouts(&tx)?;
        let digests = || -> Result<Vec<Digest>, ShenkoError> {
            [ReadScope::CommittedStep { step_id: step }, ReadScope::StagedInputs { step_id: step },
                ReadScope::StepInputRetirement { step_id: step }, ReadScope::DisposedEvents { event_ids: vec![event] },
                ReadScope::DisposedInbox { event_ids: vec![event] },
            ].iter().map(|scope| read_range_digest(&tx, &tables[scope.table()], Some(scope))).collect()
        };
        let before = digests()?;
        add(earlier, other, "committed")?;
        assert_eq!(digests()?, before);
        add(step, event, "committed")?;
        assert!(digests()?.iter().zip(&before).all(|(now, before)| now != before));
        Ok(())
    }

    /// One row-engine journey: held cached SQL and FTS, an absent range, an
    /// already stepped cursor, writes hidden from the observer, hidden DDL,
    /// and a real expanding BLOB primary key. Public S1 below separately
    /// exercises the real subject/authority path; this head is only the row
    /// engine's carried metadata, not a claim of controller authority.
    #[test]
    fn capture_observes_cached_sql_and_refuses_unrepresented_state() -> anyhow::Result<()> {
        use shenko_types::{ids::{BranchId, ControllerEpoch, RecordRevision, RuntimeGeneration},
            subject::{GenesisRef, SubjectMode}};
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("capture.db"), dir.path().join("cas"))?;
        let head = SubjectBranchHead {
            branch_origin: None, agent_id: EntityId::new(), branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(), controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id: store.ledger.ledger_id(), genesis_id: EntityId::new() },
            committed_step_no: 0, committed_step_id: None,
            committed_at: CommitRef::new(store.ledger.ledger_id(), LedgerSeq(0)),
            next_step_id: EntityId::new(), mode: SubjectMode::Active,
            mode_reason_ref: None, record_revision: RecordRevision(0),
        };
        let input = || RowTransitionInput {
            action_id: head.next_step_id, input_digest: Digest::blake3(b"row engine journey"), head: &head,
        };
        let mut conn = store.ledger.conn.lock();
        conn.execute_batch("CREATE TABLE capture_rows(id INTEGER PRIMARY KEY,body TEXT,payload BLOB);
            CREATE TABLE capture_absent(id INTEGER PRIMARY KEY);
            CREATE TABLE capture_range(id INTEGER PRIMARY KEY,payload BLOB);
            WITH RECURSIVE sequence(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM sequence WHERE n<4096)
                INSERT INTO capture_range SELECT n,zeroblob(1024) FROM sequence;
            CREATE VIRTUAL TABLE capture_search USING fts5(body,content='capture_rows',content_rowid='id');
            CREATE TRIGGER capture_insert AFTER INSERT ON capture_rows BEGIN
                INSERT INTO capture_search(rowid,body) VALUES(new.id,new.body); END;
            CREATE TRIGGER capture_update AFTER UPDATE ON capture_rows BEGIN
                INSERT INTO capture_search(capture_search,rowid,body) VALUES('delete',old.id,old.body);
                INSERT INTO capture_search(rowid,body) VALUES(new.id,new.body); END;
            INSERT INTO capture_rows VALUES(1,'before',X'00ff');
            INSERT INTO subject_head_history VALUES('guard','row-agent','row-branch','{}',7);")?;
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // Hold both cached statements across authorizer installation. A
            // cache flush alone cannot observe these already checked-out SQLs.
            let mut update = tx.prepare_cached("UPDATE capture_rows SET body=?1,payload=?2 WHERE id=1")?;
            let mut absence = tx.prepare_cached("SELECT count(*) FROM capture_absent")?;
            let mut evaluations = 0;
            let (transition, (generated, original_commit, original_time)) = store.capture_row_transition_with_ranges(
                &tx, input(), |commit, at| {
                    evaluations += 1;
                    let id = EntityId::new();
                    let absent: i64 = absence.query_row([], |row| row.get(0)).map_err(storage_error)?;
                    assert_eq!(absent, 0);
                    let historical: i64 = tx.query_row("SELECT count(*) FROM capture_range", [], |row| row.get(0))
                        .map_err(storage_error)?;
                    assert_eq!(historical, 4096);
                    update.execute(params![format!("captured {id} {at}"), [1u8, 2, 255].as_slice()])
                        .map_err(storage_error)?;
                    Ok((Vec::new(), (id, commit, at)))
                })?;
            drop(absence);
            drop(update);
            assert_eq!(evaluations, 1);
            assert_eq!(transition.schema_version, 2);
            let range = transition.tables.iter().find(|table| table.before.table.name == "capture_range")
                .context("the actual large read remains a range dependency")?;
            assert!(range.before.rows.is_empty() && range.read_range.is_some());
            assert!(serde_json::to_vec(&transition)?.len() < 64 * 1024,
                "historical read content is hashed, not copied into the chosen S1");
            assert_eq!(transition.result_commit, original_commit);
            assert_eq!(transition.created_at, original_time);
            let untouched: (String, Vec<u8>) = tx.query_row(
                "SELECT body,payload FROM capture_rows WHERE id=1", [], |row| Ok((row.get(0)?, row.get(1)?)))?;
            assert_eq!(untouched, ("before".into(), vec![0, 255]), "evaluation is rolled back before admission");
            let absence = transition.tables.iter().find(|table| table.before.table.name == "capture_absent")
                .context("a cached absent read must remain a complete range")?;
            assert!(absence.complete_read && absence.before.rows.is_empty());
            assert!(transition.tables.iter().any(|table| table.before.table.name == "capture_rows" && table.complete_read));
            tx.execute("INSERT INTO capture_absent VALUES(8)", [])?;
            assert!(matches!(transition.apply_rows(&tx, original_commit.seq), Err(ShenkoError::Conflict(_))),
                "a newly present row fences the same frozen result");
            assert_eq!(tx.query_row("SELECT body FROM capture_rows WHERE id=1", [], |row| row.get::<_, String>(0))?, "before");
            tx.execute("DELETE FROM capture_absent WHERE id=8", [])?;
            transition.apply_rows(&tx, original_commit.seq)?;
            let applied: (String, Vec<u8>) = tx.query_row(
                "SELECT body,payload FROM capture_rows WHERE id=1", [], |row| Ok((row.get(0)?, row.get(1)?)))?;
            assert_eq!(applied, (format!("captured {generated} {original_time}"), vec![1, 2, 255]));
            assert_eq!(evaluations, 1, "application never evaluates the callback again");
            assert_eq!(tx.query_row("SELECT count(*) FROM capture_search WHERE capture_search MATCH 'captured'", [], |row| row.get::<_, i64>(0))?, 1);
            assert_eq!(tx.query_row("SELECT count(*) FROM capture_search WHERE capture_search MATCH 'before'", [], |row| row.get::<_, i64>(0))?, 0);
        }
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut statement = tx.prepare("SELECT body FROM capture_rows")?;
            let mut cursor = statement.query([])?;
            assert!(cursor.next()?.is_some());
            let mut evaluations = 0;
            let result = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                evaluations += 1;
                Ok((Vec::new(), ()))
            });
            assert!(matches!(result, Err(ShenkoError::Conflict(message)) if message.contains("began with an active SQLite statement")));
            assert_eq!(evaluations, 0, "an active pre-observer cursor is not an observed read");
        }
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                tx.execute("UPDATE capture_rows SET body='must roll back' WHERE id=1", []).map_err(storage_error)?;
                // Deliberately remove the observer to test the independent
                // physical guard, including a column that image() normalizes.
                tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                tx.execute("UPDATE subject_head_history SET received_commit_seq=8 WHERE snapshot_id='guard'", []).map_err(storage_error)?;
                Ok((Vec::new(), ()))
            });
            assert!(matches!(result, Err(ShenkoError::Conflict(message)) if message.contains("unobserved transition write to subject_head_history")));
            assert_eq!(tx.query_row("SELECT received_commit_seq FROM subject_head_history WHERE snapshot_id='guard'", [], |row| row.get::<_, i64>(0))?, 7);
            assert_eq!(tx.query_row("SELECT body FROM capture_rows WHERE id=1", [], |row| row.get::<_, String>(0))?, "before");
            assert_eq!(tx.query_row("SELECT count(*) FROM capture_search WHERE capture_search MATCH 'before'", [], |row| row.get::<_, i64>(0))?, 1);
        }
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                tx.execute_batch("CREATE TABLE capture_surprise(id INTEGER PRIMARY KEY); INSERT INTO capture_surprise VALUES(1);")
                    .map_err(storage_error)?;
                Ok((Vec::new(), ()))
            });
            assert!(matches!(result, Err(ShenkoError::Conflict(message)) if message.contains("changed a schema or table layout")));
            assert_eq!(tx.query_row("SELECT count(*) FROM sqlite_schema WHERE name='capture_surprise'", [], |row| row.get::<_, i64>(0))?, 0);
        }
        // Unlike update_hook, preupdate observes both an implicit REPLACE
        // deletion and a WITHOUT ROWID table. The frozen change keeps the
        // original row even though the SQL statement itself was an INSERT.
        conn.execute_batch("CREATE TABLE capture_replace(id TEXT PRIMARY KEY,body TEXT) WITHOUT ROWID;
            INSERT INTO capture_replace VALUES('original','before');")?;
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (transition, ()) = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                tx.execute("INSERT OR REPLACE INTO capture_replace VALUES('original','after')", [])
                    .map_err(storage_error)?;
                Ok((Vec::new(), ()))
            })?;
            let table = transition.tables.iter().find(|table| table.before.table.name == "capture_replace")
                .context("physical replacement witness")?;
            assert_eq!(table.changes.len(), 1);
            assert!(table.changes[0].before.is_some() && table.changes[0].after.is_some());
            assert_eq!(tx.query_row("SELECT body FROM capture_replace", [], |row| row.get::<_, String>(0))?, "before");
            transition.apply_rows(&tx, LedgerSeq(1))?;
            assert_eq!(tx.query_row("SELECT body FROM capture_replace", [], |row| row.get::<_, String>(0))?, "after");
        }
        // Native v1 keeps its original wire/validator contract. A write-only
        // table and an already-proven direct task must not first copy unrelated
        // history into the capture budget and only discard it afterward.
        conn.execute_batch("CREATE TABLE capture_write_only(id INTEGER PRIMARY KEY,payload BLOB);
            INSERT INTO capture_write_only VALUES(1,zeroblob(129*1024*1024));")?;
        let seed = store.cas.seal_object(b"capture-only task fixture", "text/plain", "test", "raw", 1)?.object;
        let target_task = TaskRecord::subject_root(EntityId::new(), head.agent_id, seed.clone(), head.committed_at);
        let history_task = TaskRecord::subject_root(EntityId::new(), head.agent_id, seed, head.committed_at);
        conn.execute("INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,0,?2,0)",
            params![target_task.task_id.to_string(), serde_json::to_string(&target_task)?])?;
        conn.execute("INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq)
            VALUES(?1,0,json_set(?2,'$.memos.retained_history',printf('%0*d',66*1024*1024,0)),0)",
            params![history_task.task_id.to_string(), serde_json::to_string(&history_task)?])?;
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let projection_before: u64 = tx.query_row(
                "SELECT revision FROM context_execution_clock WHERE singleton=1", [], |row| row.get(0))?;
            let bounded = CaptureMode {
                summarize_reads: false, scopes: &BTreeMap::new(), precomputed_ranges: &BTreeMap::new(),
                direct_task: Some(&target_task), native_reads: None,
            };
            let (transition, ()) = store.capture_row_transition_inner(&tx, input(), bounded, |commit, _| {
                let current = crate::child::read_task(&tx, target_task.task_id)
                    .map_err(|error| invalid(error.to_string()))?.ok_or_else(|| invalid("target absent"))?;
                let mut updated = current;
                updated.record_revision = RecordRevision(1);
                updated.updated_commit = commit;
                crate::child::write_task(&tx, &updated).map_err(|error| invalid(error.to_string()))?;
                tx.execute("INSERT INTO capture_write_only VALUES(2,X'01')", []).map_err(storage_error)?;
                Ok((Vec::new(), ()))
            })?;
            assert_eq!(transition.schema_version, 1);
            assert!(serde_json::to_vec(&transition)?.len() < 64 * 1024);
            let tasks = transition.tables.iter().find(|table| table.before.table.name == "tasks")
                .context("bounded native task witness")?;
            crate::native_facts::validate_task_read(tasks, &target_task)?;
            let writes = transition.tables.iter().find(|table| table.before.table.name == "capture_write_only")
                .context("write-only key witness")?;
            assert!(!writes.complete_read && writes.before.rows.is_empty() && writes.changes.len() == 1);
            assert!(transition.tables.iter().all(|table| !execution_projection(&table.before.table.name)),
                "local invalidation counters must not become canonical facts");
            assert_eq!(tx.query_row("SELECT revision FROM context_execution_clock WHERE singleton=1", [],
                |row| row.get::<_, u64>(0))?, projection_before, "evaluation rolls back trigger projections");
            tx.execute_batch("CREATE TRIGGER capture_projection_changed AFTER UPDATE ON context_execution_clock BEGIN
                UPDATE capture_rows SET body='outside frozen writes' WHERE id=1; END;")?;
            assert!(matches!(transition.apply_rows(&tx, transition.result_commit.seq),
                Err(ShenkoError::Conflict(message)) if message.contains("predecessor/schema differs for tasks")),
                "the receiver must reject changed projection triggers before any factual writes");
            assert_eq!(tx.query_row("SELECT revision FROM context_execution_clock WHERE singleton=1", [],
                |row| row.get::<_, u64>(0))?, projection_before);
            assert_eq!(tx.query_row("SELECT count(*) FROM capture_write_only WHERE id=2", [],
                |row| row.get::<_, u64>(0))?, 0);
            tx.execute_batch("DROP TRIGGER capture_projection_changed")?;
            transition.apply_rows(&tx, transition.result_commit.seq)?;
            assert_eq!(tx.query_row("SELECT revision FROM context_execution_clock WHERE singleton=1", [],
                |row| row.get::<_, u64>(0))?, projection_before + 1, "one factual task update invalidates once");
            assert_eq!(tx.query_row("SELECT revision FROM context_execution_revisions WHERE binding_id=?1",
                [target_task.task_id.to_string()], |row| row.get::<_, u64>(0))?, projection_before + 1);
            assert_eq!(tx.query_row("SELECT length(payload) FROM capture_write_only WHERE id=1", [], |row| row.get::<_, i64>(0))?, 129*1024*1024);
            assert_eq!(tx.query_row("SELECT length(json_extract(data,'$.memos.retained_history')) FROM tasks WHERE task_id=?1",
                [history_task.task_id.to_string()], |row| row.get::<_, i64>(0))?, 66*1024*1024);
        }
        // A local rebuildable index cannot silently become a semantic read
        // or a new source write. Only the known factual-row triggers maintain
        // it, and the physical observer independently rejects a hidden write.
        for sql in ["SELECT revision FROM context_execution_clock",
            "UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1"]
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                tx.execute_batch(sql).map_err(storage_error)?;
                Ok((Vec::new(), ()))
            });
            assert!(matches!(result, Err(ShenkoError::Conflict(message))
                if message.contains("directly accessed a local execution projection")));
        }
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let before: u64 = tx.query_row("SELECT revision FROM context_execution_clock WHERE singleton=1", [],
                |row| row.get(0))?;
            let result = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                tx.authorizer(None::<fn(AuthContext<'_>) -> Authorization>);
                tx.execute("UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1", [])
                    .map_err(storage_error)?;
                Ok((Vec::new(), ()))
            });
            assert!(matches!(result, Err(ShenkoError::Conflict(message))
                if message.contains("direct physical write to a local execution projection")));
            assert_eq!(tx.query_row("SELECT revision FROM context_execution_clock WHERE singleton=1", [],
                |row| row.get::<_, u64>(0))?, before);
        }
        conn.execute_batch("CREATE TABLE capture_keys(id BLOB PRIMARY KEY,value INTEGER);
            INSERT INTO capture_keys VALUES(zeroblob(48*1024*1024),1);")?;
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let result = store.capture_row_transition_with_ranges(&tx, input(), |_, _| {
                tx.execute("UPDATE capture_keys SET value=2", []).map_err(storage_error)?;
                Ok((Vec::new(), ()))
            });
            let error = result.err().context("expanded JSON key must exceed the remaining capture budget")?;
            assert!(matches!(&error, ShenkoError::Conflict(message) if message == ROW_CAPTURE_REFUSAL));
            assert!(capture_budget_refusal(&error));
            assert_eq!(tx.query_row("SELECT value FROM capture_keys", [], |row| row.get::<_, i64>(0))?, 1);
            assert_eq!(tx.query_row("SELECT count(*) FROM commit_log", [], |row| row.get::<_, i64>(0))?, 0);
            assert_eq!(tx.query_row("SELECT count(*) FROM control_prepared_transitions", [], |row| row.get::<_, i64>(0))?, 0);
        }
        Ok(())
    }

    #[test]
    fn insert_only_tasks_with_verified_projection_trigger_omits_complete_read_and_refuses_tampering() -> anyhow::Result<()> {
        use shenko_types::{
            ids::{BranchId, ControllerEpoch, RecordRevision, RuntimeGeneration},
            subject::{GenesisRef, SubjectMode},
        };
        let src_dir = tempfile::tempdir()?;
        let dst_dir = tempfile::tempdir()?;
        let source = Store::open(src_dir.path().join("source.db"), src_dir.path().join("cas"))?;
        let replica = Store::open(dst_dir.path().join("replica.db"), dst_dir.path().join("cas"))?;
        let agent_id = EntityId::new();
        let branch_id = BranchId::new();
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id,
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id: source.ledger.ledger_id(), genesis_id: EntityId::new() },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: CommitRef::new(source.ledger.ledger_id(), LedgerSeq(0)),
            next_step_id: EntityId::new(),
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let seed_src = source.cas.seal_object(b"insert-only task", "text/plain", "test", "raw", 1)?.object;
        let seed_dst = replica.cas.seal_object(b"parked task", "text/plain", "test", "raw", 1)?.object;
        let mut parked_task = TaskRecord::subject_root(head.subject_root_task_id, agent_id, seed_dst, head.committed_at);
        parked_task.dispatch_eligibility = shenko_types::task::DispatchEligibility::Parked {
            reason_ref: EntityId::new(),
            until_utc: None,
        };
        parked_task.record_revision = RecordRevision(1);
        {
            let dst_conn = replica.ledger.conn.lock();
            dst_conn.execute(
                "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,?2,?3,0)",
                params![
                    parked_task.task_id.to_string(),
                    parked_task.record_revision.0 as i64,
                    serde_json::to_string(&parked_task)?
                ],
            )?;
        }
        let inserted_task = TaskRecord::subject_root(EntityId::new(), agent_id, seed_src, head.committed_at);
        let transition = {
            let mut src_conn = source.ledger.conn.lock();
            let tx = src_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let (transition, ()) = source.capture_row_transition_with_ranges(
                &tx,
                RowTransitionInput {
                    action_id: head.next_step_id,
                    input_digest: Digest::blake3(b"insert-only task"),
                    head: &head,
                },
                |_, _| {
                    tx.execute(
                        "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,0,?2,0)",
                        params![
                            inserted_task.task_id.to_string(),
                            serde_json::to_string(&inserted_task).map_err(|error| invalid(error.to_string()))?
                        ],
                    )
                    .map_err(storage_error)?;
                    Ok((Vec::new(), ()))
                },
            )?;
            transition
        };
        let tasks = transition
            .tables
            .iter()
            .find(|table| table.before.table.name == "tasks")
            .context("tasks transition missing")?;
        assert!(!tasks.complete_read, "verified context_revision_tasks_insert must not mark tasks as complete_read");
        assert!(tasks.read_range.is_none(), "insert-only write to tasks must omit read_range");
        assert_eq!(tasks.changes.len(), 1);
        {
            let mut dst_conn = replica.ledger.conn.lock();
            let tx = dst_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            transition.apply_rows(&tx, LedgerSeq(1))?;
            tx.commit()?;
        }
        assert!(replica.get_task(inserted_task.task_id)?.is_some());
        assert!(replica.get_task(parked_task.task_id)?.is_some());
        let mut src_conn = source.ledger.conn.lock();
        src_conn.execute_batch(
            "DROP TRIGGER context_revision_tasks_insert;\
             CREATE TRIGGER context_revision_tasks_insert AFTER INSERT ON tasks BEGIN \
               UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1 AND EXISTS (SELECT 1 FROM tasks);\
             END;",
        )?;
        let tx = src_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tampered = source.capture_row_transition_with_ranges(
            &tx,
            RowTransitionInput {
                action_id: EntityId::new(),
                input_digest: Digest::blake3(b"tampered trigger"),
                head: &head,
            },
            |_, _| {
                let another = TaskRecord::subject_root(EntityId::new(), agent_id, inserted_task.input_ref.clone(), head.committed_at);
                tx.execute(
                    "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,0,?2,0)",
                    params![
                        another.task_id.to_string(),
                        serde_json::to_string(&another).map_err(|error| invalid(error.to_string()))?
                    ],
                )
                .map_err(storage_error)?;
                Ok((Vec::new(), ()))
            },
        );
        assert!(
            matches!(&tampered, Err(ShenkoError::Conflict(message)) if message.contains("non-canonical execution projection trigger")),
            "tampered context_revision trigger must be refused"
        );
        Ok(())
    }
}
