//! Exact predecessor facts for an ordered Store action.
//!
//! The ordinary cognition snapshot owns validation. This module
//! only makes its immutable rows and object closure shareable through CAS:
//! hash-partitioned pages retain unchanged subtrees across successive actions.
//! No second task database, execution loop or replacement merge policy lives
//! here. A recovered physical-send grant is still evidence, never permission
//! to repeat a send.
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufReader, Read};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::{self, DeserializeOwned, DeserializeSeed, IgnoredAny, MapAccess, Visitor}};
use shenko_types::{
    authority::CommitAdmission,
    error::{ControlPreparationRecord, ShenkoError},
    ids::EntityId,
    object::{Digest, ObjectRef},
    subject::{SubjectBranchHead, SubjectStep},
    task::TaskRecord,
};

use crate::{CognitionSnapshotOptions, Store};
use crate::cas::PendingObjectGraph;
use crate::cognition_archive::{CognitionDerivative, CognitionManifest, CognitionRow};

const PAGE_CAPACITY: usize = 32;
const PAGE_CODEC: &str = "store-control-page";
pub(crate) const ROOT_CODEC: &str = "store-control-predecessor";
/// Codec 3 keeps codec 2's frozen membership in hash-partitioned pages.
pub(crate) const PAGED_INVENTORY_MAJOR: u32 = 3;
const INVENTORY_KIND: &str = "inventory";

pub(crate) struct HistoricalControlPredecessor {
    pub head: SubjectBranchHead,
    pub source_ledger_id: EntityId,
    pub fingerprint: Digest,
}

/// 完整校验 CAS 字节流，同时让 serde 只保留历史恢复所需字段。
struct HistoricalSnapshotReader<R> {
    reader: R,
    hasher: blake3::Hasher,
    consumed: u64,
}

impl<R: Read> Read for HistoricalSnapshotReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.hasher.update(&buffer[..count]);
        self.consumed += count as u64;
        Ok(count)
    }
}

struct HistoricalPredecessorSeed;

impl<'de> DeserializeSeed<'de> for HistoricalPredecessorSeed {
    type Value = HistoricalPredecessorFields;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct FieldsVisitor;

        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = HistoricalPredecessorFields;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a control predecessor snapshot")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = HistoricalPredecessorFields::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "head" => {
                            ensure_none(&fields.head, "head").map_err(de::Error::custom)?;
                            fields.head = Some(map.next_value()?);
                        }
                        "manifest" => {
                            ensure_none(&fields.manifest, "manifest").map_err(de::Error::custom)?;
                            fields.manifest = Some(map.next_value_seed(HistoricalManifestSeed)?);
                        }
                        _ => { map.next_value::<IgnoredAny>()?; }
                    }
                }
                if let Some(manifest) = fields.manifest.take() {
                    fields.source_ledger_id = manifest.source_ledger_id;
                    fields.fingerprint = manifest.fingerprint;
                }
                Ok(fields)
            }
        }

        deserializer.deserialize_map(FieldsVisitor)
    }
}

#[derive(Default)]
struct HistoricalPredecessorFields {
    head: Option<SubjectBranchHead>,
    manifest: Option<HistoricalManifestFields>,
    source_ledger_id: Option<EntityId>,
    fingerprint: Option<Digest>,
}

struct HistoricalManifestSeed;

impl<'de> DeserializeSeed<'de> for HistoricalManifestSeed {
    type Value = HistoricalManifestFields;

    fn deserialize<D>(self, deserializer: D) -> std::result::Result<Self::Value, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct ManifestVisitor;

        impl<'de> Visitor<'de> for ManifestVisitor {
            type Value = HistoricalManifestFields;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("a snapshot manifest")
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut fields = HistoricalManifestFields::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "source_ledger_id" => {
                            ensure_none(&fields.source_ledger_id, "source_ledger_id").map_err(de::Error::custom)?;
                            fields.source_ledger_id = Some(map.next_value()?);
                        }
                        "fingerprint" => {
                            ensure_none(&fields.fingerprint, "fingerprint").map_err(de::Error::custom)?;
                            fields.fingerprint = Some(map.next_value()?);
                        }
                        _ => { map.next_value::<IgnoredAny>()?; }
                    }
                }
                Ok(fields)
            }
        }

        deserializer.deserialize_map(ManifestVisitor)
    }
}

#[derive(Default)]
struct HistoricalManifestFields {
    source_ledger_id: Option<EntityId>,
    fingerprint: Option<Digest>,
}

fn ensure_none<T>(value: &Option<T>, field: &str) -> std::result::Result<(), String> {
    if value.is_some() {
        return Err(format!("duplicate `{field}` field"));
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    key: String,
    value: ObjectRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Edge {
    nibble: u8,
    child: ObjectRef,
}

/// A tree page holds keyed entries for rows, roots and derivatives, and bare
/// digests for a codec-3 object inventory.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Page<T> {
    schema_version: u32,
    kind: String,
    entries: Vec<T>,
    children: Vec<Edge>,
}

trait TreeKey {
    fn tree_key(&self) -> &str;
}

impl TreeKey for Entry {
    fn tree_key(&self) -> &str { &self.key }
}

impl TreeKey for Digest {
    fn tree_key(&self) -> &str { &self.0 }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Predecessor {
    schema_version: u32,
    head: SubjectBranchHead,
    /// Only snapshot metadata. The arrays below are stored in immutable pages.
    manifest: CognitionManifest,
    row_count: usize,
    object_count: usize,
    /// Codec 2 freezes digest membership, including optional bare hints that
    /// were available at capture. Later CAS publication cannot grow this set.
    /// Codec 1 retains its original live-discovery reader and has no such field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    object_inventory: Option<Vec<Digest>>,
    /// Codec 3 keeps the same membership in an `inventory` page tree, so
    /// successive captures share every unchanged page instead of repeating
    /// the whole list in each root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    inventory: Option<ObjectRef>,
    root_count: usize,
    derivative_count: usize,
    rows: ObjectRef,
    roots: ObjectRef,
    derivatives: ObjectRef,
}

/// Retained evidence is not an installed state transition. Ordinary cognition
/// deliberately parks imported work and does not carry all local control rows;
/// a caller must not use this snapshot to re-execute S1 on another ledger.
#[derive(Debug)]
pub struct ControlPredecessorEvidence {
    pub source_ledger_id: EntityId,
    pub fingerprint: Digest,
    pub original_source: bool,
    pub original_head: SubjectBranchHead,
}

fn failure(error: anyhow::Error) -> ShenkoError {
    ShenkoError::conflict(format!("ordered action predecessor: {error:#}"))
}

// Preserve this one fresh-preparation outcome, never reinterpret an error
// from immutable predecessor inspection or from a chosen action's apply.
fn preparation_failure(error: anyhow::Error) -> ShenkoError {
    match error.downcast::<ShenkoError>() {
        Ok(error @ ShenkoError::ControlPreparationChanged { .. }) => error,
        Ok(error) => failure(error.into()),
        Err(error) => failure(error),
    }
}

fn preparation_changed(
    subject_id: EntityId, record: ControlPreparationRecord, record_id: EntityId,
    expected_revision: u64, actual_revision: u64,
) -> anyhow::Error {
    ShenkoError::ControlPreparationChanged {
        subject_id, record, record_id, expected_revision, actual_revision,
    }.into()
}

impl Store {
    pub(crate) fn historical_control_predecessor(
        &self, reference: &ObjectRef,
    ) -> Result<HistoricalControlPredecessor> {
        ensure!(reference.codec.name == ROOT_CODEC && matches!(reference.codec.major, 1 | 2)
            && reference.media_type == "application/json", "unsupported historical snapshot object type");
        let file = self.cas.open_retained_object(&reference.digest)
            .map_err(|error| anyhow::anyhow!("open historical snapshot: {error}"))?;
        let mut reader = HistoricalSnapshotReader {
            reader: file,
            hasher: blake3::Hasher::new(),
            consumed: 0,
        };
        // Parse the complete stream that is hashed. Keeping only the selected
        // historical fields in memory avoids both truncated JSON and retaining
        // the full predecessor row pages during startup recovery.
        let predecessor = {
            let buffered = BufReader::with_capacity(64 * 1024, &mut reader);
            let mut stream = serde_json::Deserializer::from_reader(buffered);
            let predecessor = HistoricalPredecessorSeed.deserialize(&mut stream)?;
            stream.end()?;
            predecessor
        };
        let digest = Digest(format!("blake3:{}", reader.hasher.finalize().to_hex()));
        ensure!(reader.consumed == reference.bytes && digest == reference.digest,
            "historical snapshot length or digest differs");
        Ok(HistoricalControlPredecessor {
            head: predecessor.head.context("snapshot head is absent")?,
            source_ledger_id: predecessor.source_ledger_id.context("snapshot source ledger is absent")?,
            fingerprint: predecessor.fingerprint.context("snapshot fingerprint is absent")?,
        })
    }

    pub(crate) fn prepare_step_commit_predecessor_for_admission(
        &self, head: &SubjectBranchHead, expected_steps: &[SubjectStep],
    ) -> Result<ObjectRef, ShenkoError> {
        let previous = match expected_steps {
            [previous] => previous,
            _ => return Err(ShenkoError::conflict("S1 predecessor requires exactly one previous step")),
        };
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction().map_err(crate::store::storage_error)?;
        let actual: SubjectBranchHead = serde_json::from_str(&tx.query_row(
            "SELECT data FROM subject_branch_heads WHERE agent_id=?1 AND branch_id=?2",
            rusqlite::params![head.agent_id.to_string(), head.branch_id.0.to_string()],
            |row| row.get::<_, String>(0),
        ).map_err(crate::store::storage_error)?)?;
        if serde_json::to_value(&actual)? != serde_json::to_value(head)? {
            return Err(ShenkoError::conflict("subject predecessor changed before S1 capture"));
        }
        let actual: SubjectStep = serde_json::from_str(&tx.query_row(
            "SELECT data FROM subject_steps WHERE step_id=?1",
            [previous.step_id.to_string()], |row| row.get::<_, String>(0),
        ).map_err(crate::store::storage_error)?)?;
        if serde_json::to_value(&actual)? != serde_json::to_value(previous)? {
            return Err(ShenkoError::conflict("registered step changed before S1 capture"));
        }
        drop(tx);
        self.cas.seal_object(&serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "kind": "store.control_step_commit_predecessor",
            "head": head,
            "previous_step": previous,
        }))?, "application/json", "commit-authority", "store-control-step-commit-predecessor", 1)
            .map(|sealed| sealed.object).map_err(Into::into)
    }

    /// Capture one consistent read snapshot before consensus, and require the
    /// exact head the caller used to construct its action. Final row CAS still
    /// happens at the existing Store transaction boundary.
    pub fn prepare_control_predecessor(&self, head: &SubjectBranchHead) -> Result<ObjectRef, ShenkoError> {
        self.prepare_control_predecessor_for_admission(head, &[], &[])
    }

    /// Every expected task/ancestor and registered step must belong to the
    /// SAME SQLite snapshot as the head. Comparing the immutable extracted
    /// rows after the read transaction closes does not re-read live state.
    pub fn prepare_control_predecessor_for_admission(
        &self, head: &SubjectBranchHead, expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
    ) -> Result<ObjectRef, ShenkoError> {
        self.prepare_control_predecessor_inner(head, expected_tasks, expected_steps).map_err(preparation_failure)
    }

    fn prepare_control_predecessor_inner(
        &self, head: &SubjectBranchHead, expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
    ) -> Result<ObjectRef> {
        let _phase = crate::timing::Phase::bound("control.predecessor", crate::timing::Binding {
            subject_id: Some(head.agent_id), ..Default::default()
        });
        let (export, declared_roots, external) = crate::timing::measure("control.snapshot", || {
            self.export_cognition_for_control(&CognitionSnapshotOptions {
                include_git_history: false,
                historical_controller_epoch: Some(head.controller_epoch.0),
                historical_commit_seq: Some(head.committed_at.seq.0),
                ..Default::default()
            })
        })?;
        let mut manifest = export.manifest;
        crate::timing::measure("control.validate", || self.validate_fresh_control_manifest(&manifest))?;
        let actual = manifest.rows.iter().find(|row| row.table == "subject_branch_heads"
            && row.key == head.agent_id.to_string()).context("snapshot has no requested subject head")?;
        let actual: SubjectBranchHead = serde_json::from_str(actual.value("data").context("head body missing")?)?;
        if actual.record_revision > head.record_revision
            && actual.agent_id == head.agent_id && actual.branch_id == head.branch_id
            && actual.subject_root_task_id == head.subject_root_task_id
            && actual.controller_epoch == head.controller_epoch
            && actual.software_generation == head.software_generation
            && actual.genesis_ref == head.genesis_ref && actual.branch_origin == head.branch_origin
            && actual.mode == head.mode && actual.mode_reason_ref == head.mode_reason_ref
            && actual.committed_at.ledger_id == head.committed_at.ledger_id
            && ((actual.committed_at.seq > head.committed_at.seq
                    && actual.committed_step_no > head.committed_step_no)
                || (actual.committed_at == head.committed_at
                    && actual.committed_step_no == head.committed_step_no
                    && actual.committed_step_id == head.committed_step_id
                    && actual.next_step_id != head.next_step_id))
        {
            return Err(preparation_changed(head.agent_id, ControlPreparationRecord::SubjectHead,
                head.agent_id, head.record_revision.0, actual.record_revision.0));
        }
        ensure!(serde_json::to_value(&actual)? == serde_json::to_value(head)?, "subject predecessor changed before snapshot capture");
        for task in expected_tasks {
            let actual = manifest.rows.iter().find(|row| row.table == "tasks" && row.key == task.task_id.to_string())
                .and_then(|row| row.value("data")).context("expected task is absent from the frozen snapshot")?;
            let actual: serde_json::Value = serde_json::from_str(actual)?;
            if actual != serde_json::to_value(task)? {
                let observed: TaskRecord = serde_json::from_value(actual)?;
                if observed.record_revision > task.record_revision
                    && observed.record_schema_version == task.record_schema_version
                    && observed.task_id == task.task_id && observed.agent_id == head.agent_id
                    && observed.agent_id == task.agent_id && observed.task_revision == task.task_revision
                    && observed.conversation_id == task.conversation_id && observed.owner == task.owner
                    && observed.background == task.background && observed.kind == task.kind
                    && observed.definition_version == task.definition_version
                    && observed.implementation_ref == task.implementation_ref && observed.input_ref == task.input_ref
                    && observed.created_by_step_id == task.created_by_step_id && observed.created_commit == task.created_commit
                {
                    return Err(preparation_changed(head.agent_id, ControlPreparationRecord::Task,
                        task.task_id, task.record_revision.0, observed.record_revision.0));
                }
                anyhow::bail!("task or ancestor changed before snapshot capture");
            }
        }
        for step in expected_steps {
            let actual = manifest.rows.iter().find(|row| row.table == "subject_steps" && row.key == step.step_id.to_string())
                .and_then(|row| row.value("data")).context("expected step is absent from the frozen snapshot")?;
            let actual: serde_json::Value = serde_json::from_str(actual)?;
            if actual != serde_json::to_value(step)? {
                let observed: SubjectStep = serde_json::from_value(actual)?;
                if observed.record_revision > step.record_revision
                    && observed.step_id == step.step_id && observed.branch_id == head.branch_id
                    && observed.branch_id == step.branch_id && observed.step_no == step.step_no
                    && observed.expected_parent_commit == step.expected_parent_commit
                    && observed.controller_epoch == step.controller_epoch && observed.controller_epoch == head.controller_epoch
                    && observed.software_generation == step.software_generation && observed.software_generation == head.software_generation
                    && observed.created_by_step_id == step.created_by_step_id
                {
                    return Err(preparation_changed(head.agent_id, ControlPreparationRecord::Step,
                        step.step_id, step.record_revision.0, observed.record_revision.0));
                }
                anyhow::bail!("registered step changed before snapshot capture");
            }
        }

        let _pages = crate::timing::Phase::new("control.seal_pages");
        let row_count = manifest.rows.len();
        let object_count = manifest.objects.len();
        let inventory = manifest.objects.iter().map(|object| object.digest.clone()).collect::<BTreeSet<_>>();
        ensure!(inventory.len() == object_count, "snapshot repeats an object identity");
        let derivative_count = manifest.derivatives.len();
        // Page-index direct references, not the expanded object inventory.
        // The frozen digest membership has its own page tree, so a capture
        // only writes the pages whose digests changed.
        let mut roots = BTreeMap::new();
        for mut reference in self.roots_in_inventory(declared_roots, external, &inventory) {
            reference.locator.clear();
            let key = Digest::blake3(&serde_json::to_vec(&reference)?).0;
            roots.insert(key.clone(), Entry { key, value: reference });
        }
        let roots = roots.into_values().collect::<Vec<_>>();
        let root_count = roots.len();
        // The partially moved export retains its publication lease through
        // this entire call. Pending child references stay inside the graph
        // builder; the ordinary durable root seal follows the child barrier.
        Ok(self.cas.seal_graph_root("application/json", "commit-authority", ROOT_CODEC, PAGED_INVENTORY_MAJOR, |graph| {
            let rows = std::mem::take(&mut manifest.rows).into_iter().map(|row| {
                Ok(Entry { key: format!("{}\u{1f}{}", row.table, row.key),
                    value: write_control_value(graph, &row, "store-control-row")? })
            }).collect::<Result<Vec<_>>>()?;
            manifest.objects.clear();
            let derivatives = std::mem::take(&mut manifest.derivatives).into_iter().map(|frame| {
                Ok(Entry { key: format!("{}\u{1f}{}", frame.window_id, frame.idx),
                    value: write_control_value(graph, &frame, "store-control-derivative")? })
            }).collect::<Result<Vec<_>>>()?;
            let root = Predecessor {
                schema_version: PAGED_INVENTORY_MAJOR, head: head.clone(), manifest,
                row_count, object_count, root_count, derivative_count, object_inventory: None,
                inventory: Some(write_control_tree(graph, INVENTORY_KIND, inventory.into_iter().collect(), 0)?),
                rows: write_control_tree(graph, "rows", rows, 0)?,
                roots: write_control_tree(graph, "roots", roots, 0)?,
                derivatives: write_control_tree(graph, "derivatives", derivatives, 0)?,
            };
            Ok(serde_json::to_vec(&root)?)
        })?.object)
    }

    /// Verify retained source evidence without changing any live Store rows.
    /// Exact original-source replay has separate action-specific preconditions;
    /// unavailable materialization requires a real availability branch and a
    /// reconciliation record, not an epoch/CommitRef rewrite of the old plan.
    pub fn inspect_control_predecessor(
        &self, reference: &ObjectRef, admission: &CommitAdmission,
    ) -> Result<ControlPredecessorEvidence, ShenkoError> {
        self.inspect_control_predecessor_inner(reference, admission, &[], &[], None).map_err(failure)
    }

    /// A typed action which narrows a shared read range must still prove that
    /// its exact source task/ancestor and creator reads belong to the admitted
    /// predecessor. This reads immutable evidence, never installs those rows.
    pub(crate) fn inspect_control_predecessor_for_admission(
        &self, reference: &ObjectRef, admission: &CommitAdmission,
        expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
    ) -> Result<ControlPredecessorEvidence, ShenkoError> {
        self.inspect_control_predecessor_inner(reference, admission, expected_tasks, expected_steps, None)
            .map_err(|error| ShenkoError::other(format!("invalid typed action predecessor: {error:#}")))
    }

    pub(crate) fn inspect_direct_native_predecessor(
        &self, reference: &ObjectRef, admission: &CommitAdmission,
        expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep], childless: Option<EntityId>,
    ) -> Result<ControlPredecessorEvidence, ShenkoError> {
        self.inspect_control_predecessor_inner(reference, admission, expected_tasks, expected_steps, childless)
            .map_err(|error| ShenkoError::other(format!("invalid direct native predecessor: {error:#}")))
    }

    fn inspect_control_predecessor_inner(
        &self, reference: &ObjectRef, admission: &CommitAdmission,
        expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep], childless: Option<EntityId>,
    ) -> Result<ControlPredecessorEvidence> {
        let _phase = crate::timing::Phase::bound("control.inspect", crate::timing::Binding {
            subject_id: Some(admission.subject_id), action_id: Some(admission.action_id),
            operation_id: admission.operation_id, attempt_id: admission.attempt_id,
            ..Default::default()
        });
        ensure!(reference.codec.name == ROOT_CODEC && matches!(reference.codec.major, 1..=PAGED_INVENTORY_MAJOR)
            && reference.media_type == "application/json", "unsupported snapshot object type");
        let root: Predecessor = serde_json::from_slice(&self.verified_control_bytes(reference)?)?;
        ensure!(root.schema_version == reference.codec.major && admission.schema_version == 1
            && root.head.agent_id == admission.subject_id && root.head.branch_id == admission.branch_id
            && root.head.controller_epoch == admission.controller_epoch
            && root.head.software_generation == admission.software_generation
            && admission.expected_parent.is_none_or(|parent| parent == root.head.committed_at)
            && admission.expected_head_revision.is_none_or(|revision| revision == root.head.record_revision),
            "snapshot does not bind the original ordered action");
        let inventory = match (root.schema_version, root.object_inventory.as_ref(), root.inventory.as_ref()) {
            (1, None, None) => None,
            (2, Some(objects), None) => {
                ensure!(root.manifest.schema >= 13 && objects.len() == root.object_count
                    && objects.windows(2).all(|pair| pair[0] < pair[1]),
                    "snapshot inventory count, order or capability differs");
                Some(objects.iter().cloned().collect::<BTreeSet<_>>())
            }
            // The tree reader already refuses a repeated, misplaced or
            // missing digest against the exact object count.
            (PAGED_INVENTORY_MAJOR, None, Some(tree)) => {
                ensure!(root.manifest.schema >= crate::cognition_archive::PAGED_INVENTORY_SCHEMA,
                    "snapshot inventory capability differs");
                Some(self.read_control_tree::<Digest>(INVENTORY_KIND, tree, root.object_count)?
                    .into_iter().collect::<BTreeSet<_>>())
            }
            _ => anyhow::bail!("snapshot inventory does not match its codec"),
        };
        let mut manifest = root.manifest;
        ensure!(manifest.rows.is_empty() && manifest.objects.is_empty() && manifest.derivatives.is_empty()
            && manifest.files.is_empty() && manifest.file_origins.is_empty() && manifest.git_history.is_none(),
            "control snapshot has an inline or filesystem payload");
        manifest.rows = self.read_control_tree::<Entry>("rows", &root.rows, root.row_count)?.into_iter().map(|entry| {
            let row: CognitionRow = self.read_control_value(&entry.value, "store-control-row")?;
            ensure!(entry.key == format!("{}\u{1f}{}", row.table, row.key), "row tree key differs from its body");
            Ok(row)
        }).collect::<Result<Vec<_>>>()?;
        let roots = self.read_control_tree::<Entry>("roots", &root.roots, root.root_count)?.into_iter().map(|entry| {
            ensure!(entry.key == Digest::blake3(&serde_json::to_vec(&entry.value)?).0,
                "root tree key differs from its typed reference");
            Ok(entry.value)
        }).collect::<Result<Vec<_>>>()?;
        let (objects, missing, verified_map) = crate::timing::measure("control.inspect_closure", || -> Result<_> {
            match &inventory {
                Some(inventory) if manifest.schema >= 13 => {
                    let verified = self.collect_closure_in_inventory_verified(&roots, inventory)?;
                    Ok((verified.objects, verified.missing, Some(verified.verified)))
                }
                Some(inventory) => {
                    let (objects, missing) = self.collect_closure_in_inventory(&roots, inventory)?;
                    Ok((objects, missing, None))
                }
                None => {
                    let (objects, missing) = self.collect_closure(&roots)?;
                    Ok((objects, missing, None))
                }
            }
        })?;
        ensure!(missing.is_empty() && objects.len() == root.object_count, "snapshot object closure is incomplete");
        ensure!(inventory.as_ref().is_none_or(|expected|
            objects.iter().map(|object| &object.digest).eq(expected.iter())),
            "snapshot object identities differ from the frozen inventory");
        manifest.objects = objects;
        manifest.derivatives = self.read_control_tree::<Entry>("derivatives", &root.derivatives, root.derivative_count)?.into_iter().map(|entry| {
            let frame: CognitionDerivative = self.read_control_value(&entry.value, "store-control-derivative")?;
            ensure!(entry.key == format!("{}\u{1f}{}", frame.window_id, frame.idx), "derivative tree key differs from its body");
            ensure!(Digest::blake3(&frame.bytes).0 == frame.blake3, "derivative bytes differ from their digest");
            Ok(frame)
        }).collect::<Result<Vec<_>>>()?;
        crate::timing::measure("control.validate", || match &verified_map {
            Some(verified) => self.validate_control_manifest_with_verified(&manifest, verified, &root.head),
            None => self.validate_control_manifest(&manifest),
        })?;
        let actual: SubjectBranchHead = serde_json::from_str(manifest.rows.iter()
            .find(|row| row.table == "subject_branch_heads" && row.key == root.head.agent_id.to_string())
            .and_then(|row| row.value("data")).context("snapshot subject head is absent")?)?;
        ensure!(serde_json::to_value(&actual)? == serde_json::to_value(&root.head)?, "snapshot head differs from root binding");
        for task in expected_tasks {
            let actual = manifest.rows.iter().find(|row| row.table == "tasks" && row.key == task.task_id.to_string())
                .and_then(|row| row.value("data")).context("typed task is absent from the frozen snapshot")?;
            ensure!(serde_json::from_str::<serde_json::Value>(actual)? == serde_json::to_value(task)?,
                "typed task or ancestor differs from the frozen snapshot");
        }
        for step in expected_steps {
            let actual = manifest.rows.iter().find(|row| row.table == "subject_steps" && row.key == step.step_id.to_string())
                .and_then(|row| row.value("data")).context("typed creator is absent from the frozen snapshot")?;
            ensure!(serde_json::from_str::<serde_json::Value>(actual)? == serde_json::to_value(step)?,
                "typed creator differs from the frozen snapshot");
        }
        if let Some(task_id) = childless {
            for row in manifest.rows.iter().filter(|row| row.table == "tasks") {
                let task: TaskRecord = serde_json::from_str(row.value("data").context("task body absent")?)?;
                ensure!(task.record_schema_version == 1, "unsupported task schema in child absence range");
                ensure!(task.owner != (shenko_types::task::TaskOwner::Task { id: task_id }) || task.background,
                    "direct completion predecessor has ordinary owned work");
            }
        }
        let source_ledger_id = manifest.source_ledger_id;
        let fingerprint = manifest.fingerprint.clone();
        Ok(ControlPredecessorEvidence { source_ledger_id, fingerprint,
            original_source: source_ledger_id == self.ledger.ledger_id(), original_head: root.head })
    }

    fn verified_control_bytes(&self, reference: &ObjectRef) -> Result<Vec<u8>> {
        let bytes = self.cas.read_object(&reference.digest)?;
        ensure!(bytes.len() as u64 == reference.bytes && Digest::blake3(&bytes) == reference.digest,
            "snapshot object length or digest differs");
        Ok(bytes)
    }

    fn read_control_value<T: DeserializeOwned>(&self, reference: &ObjectRef, codec: &str) -> Result<T> {
        ensure!(reference.codec.name == codec && reference.codec.major == 1
            && reference.media_type == "application/json", "unsupported snapshot object type");
        Ok(serde_json::from_slice(&self.verified_control_bytes(reference)?)?)
    }

    fn read_control_tree<T: TreeKey + DeserializeOwned>(&self, kind: &str, reference: &ObjectRef, count: usize) -> Result<Vec<T>> {
        let mut out = Vec::new();
        let mut keys = BTreeSet::new();
        let mut pages = BTreeSet::new();
        let mut pending = vec![(reference.clone(), Vec::<u8>::new())];
        while let Some((reference, path)) = pending.pop() {
            ensure!(pages.insert(reference.digest.0.clone()), "repeated snapshot page");
            let page: Page<T> = self.read_control_value(&reference, PAGE_CODEC)?;
            ensure!(page.schema_version == 1 && page.kind == kind && path.len() <= 64
                && (page.children.is_empty() || page.entries.is_empty())
                && page.children.len() <= 16
                && (page.entries.len() <= PAGE_CAPACITY || path.len() == 64), "invalid snapshot page");
            ensure!(page.children.windows(2).all(|pair| pair[0].nibble < pair[1].nibble), "unordered snapshot children");
            for entry in page.entries {
                ensure!(out.len() < count && keys.insert(entry.tree_key().to_owned())
                    && key_matches_path(entry.tree_key(), &path), "snapshot count, key or path differs");
                out.push(entry);
            }
            for edge in page.children {
                ensure!(edge.nibble < 16 && path.len() < 64, "invalid snapshot edge");
                let mut child_path = path.clone();
                child_path.push(edge.nibble);
                pending.push((edge.child, child_path));
            }
        }
        ensure!(out.len() == count, "incomplete snapshot tree");
        Ok(out)
    }
}

fn write_control_value(graph: &mut PendingObjectGraph<'_>, value: &impl Serialize, codec: &str) -> Result<ObjectRef> {
    Ok(graph.write_object(&serde_json::to_vec(value)?, "application/json", "commit-authority", codec, 1)?)
}

fn write_control_tree<T: TreeKey + Serialize>(
    graph: &mut PendingObjectGraph<'_>, kind: &str, mut entries: Vec<T>, depth: usize,
) -> Result<ObjectRef> {
    entries.sort_by(|left, right| left.tree_key().cmp(right.tree_key()));
    ensure!(entries.windows(2).all(|pair| pair[0].tree_key() != pair[1].tree_key()), "duplicate snapshot item identity");
    let hashed: Vec<([u8; 32], T)> = entries
        .into_iter()
        .map(|entry| (*blake3::hash(entry.tree_key().as_bytes()).as_bytes(), entry))
        .collect();
    write_hashed_control_tree(graph, kind, hashed, depth)
}

fn write_hashed_control_tree<T: Serialize>(
    graph: &mut PendingObjectGraph<'_>, kind: &str, hashed: Vec<([u8; 32], T)>, depth: usize,
) -> Result<ObjectRef> {
    let mut children = Vec::new();
    let entries = if hashed.len() > PAGE_CAPACITY && depth < 64 {
        let mut buckets: [Vec<([u8; 32], T)>; 16] = std::array::from_fn(|_| Vec::new());
        for (hash, entry) in hashed {
            buckets[hash_nibble(&hash, depth) as usize].push((hash, entry));
        }
        for (nibble, group) in buckets.into_iter().enumerate() {
            if !group.is_empty() {
                children.push(Edge {
                    nibble: nibble as u8,
                    child: write_hashed_control_tree(graph, kind, group, depth + 1)?,
                });
            }
        }
        Vec::new()
    } else {
        hashed.into_iter().map(|(_, entry)| entry).collect()
    };
    write_control_value(graph, &Page { schema_version: 1, kind: kind.into(), entries, children }, PAGE_CODEC)
}

#[inline]
fn hash_nibble(hash: &[u8; 32], depth: usize) -> u8 {
    let byte = hash[depth >> 1];
    if (depth & 1) == 0 { byte >> 4 } else { byte & 15 }
}

fn key_matches_path(key: &str, path: &[u8]) -> bool {
    let hash = blake3::hash(key.as_bytes());
    let bytes = hash.as_bytes();
    path.iter().enumerate().all(|(depth, &nibble)| hash_nibble(bytes, depth) == nibble)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use shenko_types::{
        authority::CommitAdmission,
        commit::CommitRef,
        ids::{BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration},
        inbox::{InboxEvent, InboxEventKind},
        subject::{GenesisRef, SubjectMode},
    };

    /// Single-pass `prepare_control_predecessor`, `inspect_control_predecessor`,
    /// and `admission_objects` must all keep full disk-byte CAS verification
    /// (catching in-place corruption) and refuse a tampered `Predecessor` that
    /// omits a root declared by `manifest.rows` or downgrades its schema.
    #[test]
    fn control_predecessor_and_admission_objects_enforce_single_pass_integrity_and_refuse_omitted_roots() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("pred.db"), dir.path().join("cas"))?;
        let agent = EntityId::new();
        let branch = BranchId::new();
        let root_task = EntityId::new();
        let first_step = EntityId::new();
        let genesis_id = EntityId::new();
        let genesis_commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq(0));
        let dummy_ref = store.cas.seal_object(b"genesis", "text/plain", "genesis", "raw", 1)?.object;
        let genesis = shenko_types::subject::SubjectGenesis {
            genesis_id,
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: dummy_ref.clone(),
            initial_profile_ref: dummy_ref.clone(),
            home_manifest_ref: dummy_ref.clone(),
            bootstrap_event_ref: dummy_ref.clone(),
            created_commit: genesis_commit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: branch.clone(),
            subject_root_task_id: root_task,
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id: store.ledger.ledger_id(), genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: genesis_commit,
            next_step_id: first_step,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let step = SubjectStep {
            step_id: first_step,
            branch_id: branch.clone(),
            step_no: 1,
            expected_parent_commit: head.committed_at,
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
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        };
        let root_task_rec = TaskRecord::subject_root(root_task, agent, dummy_ref, genesis_commit);
        store.initialize_genesis_with(&genesis, &head, &step, &root_task_rec, None)?;

        // Seal a JSON object and an opaque artifact referenced from an inbox event.
        let child_bytes = b"opaque-payload-for-integrity-check";
        let child_ref = store.cas.seal_object(child_bytes, "application/octet-stream", "test", "raw", 1)?.object;
        let parent_json = serde_json::to_vec(&serde_json::json!({"nested_ref": child_ref}))?;
        let parent_ref = store.cas.seal_object(&parent_json, "application/json", "test", "nested", 1)?.object;
        let event = InboxEvent {
            event_id: EntityId::new(),
            kind: InboxEventKind::SystemEvent,
            source: "test".into(),
            created_at: chrono::Utc::now(),
            payload: serde_json::json!({"kind": "check", "ref": parent_ref}),
        };
        store.admit_inbox_event(event.event_id, agent, "system_event", "test", &serde_json::to_value(&event)?)?;

        let (head, _) = store.load_subject(agent)?;
        let pred_ref = store.prepare_control_predecessor(&head)?;
        let admission = CommitAdmission {
            schema_version: 1,
            subject_id: agent,
            branch_id: branch,
            conflict_key: "test/single-pass".into(),
            conflict_aliases: vec![],
            required_unconsumed: vec![],
            action_id: EntityId::new(),
            expected_parent: Some(head.committed_at),
            expected_head_revision: Some(head.record_revision),
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            operation_id: None,
            attempt_id: None,
            payload_ref: pred_ref.clone(),
        };

        // Clean inspect + single-pass admission_objects must succeed and include child_ref.
        store.inspect_control_predecessor(&pred_ref, &admission)?;
        let historical = store.historical_control_predecessor(&pred_ref)?;
        assert_eq!(historical.head.agent_id, head.agent_id);
        assert_eq!(historical.source_ledger_id, store.ledger.ledger_id());

        // Historical recovery must parse and authenticate the entire immutable
        // snapshot, including row pages beyond the former 128 KiB prefix cap.
        let large_bytes = serde_json::to_vec(&serde_json::json!({
            "archived_rows": "x".repeat(200 * 1024),
            "schema_version": 2,
            "head": head,
            "manifest": {
                "source_ledger_id": store.ledger.ledger_id(),
                "fingerprint": Digest::blake3(b"large historical snapshot")
            }
        }))?;
        assert!(large_bytes.len() > 128 * 1024);
        let large_ref = store.cas.seal_object(&large_bytes, "application/json",
            "commit-authority", ROOT_CODEC, 2)?.object;
        let historical = store.historical_control_predecessor(&large_ref)?;
        assert_eq!(historical.head.agent_id, head.agent_id);
        assert_eq!(historical.source_ledger_id, store.ledger.ledger_id());
        assert_eq!(historical.fingerprint, Digest::blake3(b"large historical snapshot"));
        let mut padded_ref = large_ref.clone();
        padded_ref.bytes += 1;
        assert!(store.historical_control_predecessor(&padded_ref).is_err());
        let large_hex = large_ref.digest.hex();
        let large_path = store.cas.base().join(&large_hex[..2]).join(&large_hex[2..4]).join(large_hex);
        let mut large_file = std::fs::OpenOptions::new().append(true).open(&large_path)?;
        // Whitespace is valid JSON padding, but it still changes the CAS object.
        large_file.write_all(b" ")?;
        assert!(store.historical_control_predecessor(&large_ref).is_err());
        assert!(store.historical_control_predecessor(&padded_ref).is_err());
        let mut trailing_bytes = large_bytes;
        trailing_bytes.extend_from_slice(b"{}");
        let trailing_ref = store.cas.seal_object(&trailing_bytes, "application/json",
            "commit-authority", ROOT_CODEC, 2)?.object;
        assert!(store.historical_control_predecessor(&trailing_ref).is_err());

        let shipped = store.admission_objects(&pred_ref)?;
        assert!(shipped.iter().any(|obj| obj.reference.digest == child_ref.digest && obj.bytes == child_bytes));

        // Tampered Predecessor that drops `parent_ref` from `root.roots` (and
        // its inventory) while `manifest.rows` still declares it must be refused!
        let mut tampered: Predecessor = serde_json::from_slice(&store.cas.read_object(&pred_ref.digest)?)?;
        let kept_roots: Vec<Entry> = store
            .read_control_tree::<Entry>("roots", &tampered.roots, tampered.root_count)?
            .into_iter()
            .filter(|entry| entry.value.digest != parent_ref.digest)
            .collect();
        let kept_inv: Vec<Digest> = store
            .read_control_tree::<Digest>(INVENTORY_KIND, tampered.inventory.as_ref().context("paged inventory")?, tampered.object_count)?
            .into_iter()
            .filter(|d| *d != parent_ref.digest && *d != child_ref.digest)
            .collect();
        tampered.root_count = kept_roots.len();
        tampered.object_count = kept_inv.len();
        let tampered_ref = store.cas.seal_graph_root("application/json", "commit-authority", ROOT_CODEC, PAGED_INVENTORY_MAJOR, |graph| {
            tampered.roots = write_control_tree(graph, "roots", kept_roots, 0)?;
            tampered.inventory = Some(write_control_tree(graph, INVENTORY_KIND, kept_inv, 0)?);
            Ok(serde_json::to_vec(&tampered)?)
        })?.object;
        assert!(
            store.inspect_control_predecessor(&tampered_ref, &admission).is_err(),
            "inspect_control_predecessor must refuse a predecessor omitting declared row roots",
        );

        // Corrupt `child_ref` on disk in-place (preserving exact length):
        // single-pass prepare, inspect, and admission_objects MUST all fail!
        let hex = child_ref.digest.hex();
        let child_path = store.cas.base().join(&hex[..2]).join(&hex[2..4]).join(hex);
        let damaged = vec![b'X'; child_bytes.len()];
        std::fs::write(&child_path, &damaged)?;
        assert!(store.admission_objects(&pred_ref).is_err(), "admission_objects must catch on-disk corruption");
        assert!(store.inspect_control_predecessor(&pred_ref, &admission).is_err(), "inspect must catch on-disk corruption");
        assert!(store.prepare_control_predecessor(&head).is_err(), "prepare must catch on-disk corruption");
        // Historical recovery authenticates the complete root bytes but does
        // not traverse or materialize its row-page closure.
        assert!(store.historical_control_predecessor(&pred_ref).is_ok(),
            "historical recovery must not claim to verify unrelated child pages");
        let root_hex = pred_ref.digest.hex();
        let root_path = store.cas.base().join(&root_hex[..2]).join(&root_hex[2..4]).join(root_hex);
        let mut damaged_root = store.cas.read_object(&pred_ref.digest)?;
        let damaged_offset = damaged_root.len() / 2;
        damaged_root[damaged_offset] ^= 1;
        std::fs::write(&root_path, &damaged_root)?;
        assert!(store.historical_control_predecessor(&pred_ref).is_err(),
            "historical recovery must catch corruption of its complete root stream");
        Ok(())
    }
}
