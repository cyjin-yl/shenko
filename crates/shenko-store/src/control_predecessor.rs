//! Exact predecessor facts for an ordered Store action.
//!
//! The ordinary cognition snapshot owns validation. This module
//! only makes its immutable rows and object closure shareable through CAS:
//! hash-partitioned pages retain unchanged subtrees across successive actions.
//! No second task database, execution loop or replacement merge policy lives
//! here. A recovered physical-send grant is still evidence, never permission
//! to repeat a send.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, ensure};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use shenko_types::{
    authority::CommitAdmission,
    error::{ControlPreparationRecord, ShenkoError},
    ids::{EntityId, LedgerSeq},
    object::{Digest, ObjectRef},
    subject::{SubjectBranchHead, SubjectStep},
    task::TaskRecord,
};

use crate::Store;
use crate::cas::PendingObjectGraph;
use crate::cognition::rows::{read_table_keys, spec_for};
use crate::cognition_archive::{CognitionDerivative, CognitionManifest, CognitionRow};

const PAGE_CAPACITY: usize = 32;
const PAGE_CODEC: &str = "store-control-page";
pub(crate) const ROOT_CODEC: &str = "store-control-predecessor";
/// Codec 3 keeps codec 2's frozen membership in hash-partitioned pages.
pub(crate) const PAGED_INVENTORY_MAJOR: u32 = 3;
/// Codec 4 carries only the rows and object closure this one action touches,
/// instead of the whole cognition snapshot and its object closure.
pub(crate) const DELTA_MAJOR: u32 = 4;
/// Ordinary children of a direct completion target are part of that action's
/// read scope. A larger owned range is a real fan-out fact, refused with its
/// own precise error rather than silently narrowing the child-absence proof.
const CHILDLESS_TASK_LIMIT: usize = 4096;
const INVENTORY_KIND: &str = "inventory";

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
    /// Codec 4 declares the exact table/key scope its row tree proves, so a
    /// reader can check the frozen set is the action's whole read scope
    /// rather than a silently reduced one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    touched: Option<Vec<TouchedTable>>,
    /// Codec 4 freezes the optional bare hints its closure traversed, so a
    /// publication that arrives after the seal cannot grow the read scope.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    optional: Option<Vec<Digest>>,
    /// Codec 4 records the direct completion target whose owned range the
    /// scope also proves. Sealing it with the scope keeps the child-absence
    /// proof inside the action, so a reader need not be told by its caller
    /// which actions carry an owned range.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    direct_target: Option<EntityId>,
}

/// One table of a scoped predecessor's read set, with the exact keys it holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TouchedTable {
    table: String,
    keys: Vec<String>,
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

/// The paged inventory of a codec-3 root. It lists what the store held when
/// an action was sealed and is read only while that action is unfinished, so
/// a retained root does not keep its pages alive.
pub(crate) fn unretained_inventory(object: &ObjectRef, bytes: &[u8]) -> Option<ObjectRef> {
    if object.codec.name != ROOT_CODEC || object.codec.major != PAGED_INVENTORY_MAJOR { return None; }
    #[derive(Deserialize)]
    struct Root { inventory: Option<ObjectRef> }
    serde_json::from_slice::<Root>(bytes).ok()?.inventory
}

fn failure(error: anyhow::Error) -> ShenkoError {
    ShenkoError::conflict(format!("ordered action predecessor: {error:#}"))
}

/// The one SQLite read snapshot a scoped predecessor freezes: the rows this
/// action reads, their verified CAS closure, and the raw declarations that
/// discovered it.
struct ControlDeltaScope {
    manifest: CognitionManifest,
    declared_roots: Vec<ObjectRef>,
    external: Vec<Digest>,
    /// `(bytes, expansion)` of every object this scope's closure verified.
    verified: crate::object_references::VerifiedObjectMap,
    /// Optional bare hints the sealed closure traversed, frozen with it.
    optional: std::collections::BTreeSet<Digest>,
    /// Owned-task keys added for a direct completion's child-absence proof.
    child_keys: Vec<String>,
}

/// The frozen row set is exactly the declared read scope: the subject's own
/// head row, every task and step the caller named, and — for a direct
/// completion — the tasks its target owns. An unexpected table, a key outside
/// the declared scope or a declared key with no row is refused, so a scoped
/// predecessor can neither smuggle in nor silently drop rows.
fn ensure_scoped_tables(
    scope: &[TouchedTable], rows: &[CognitionRow],
    expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep], direct: bool,
) -> Result<()> {
    let declared: BTreeMap<&str, &[String]> =
        scope.iter().map(|table| (table.table.as_str(), table.keys.as_slice())).collect();
    ensure!(declared.len() == scope.len(), "scoped snapshot repeats a declared table");
    ensure!(declared.get("subject_branch_heads").is_some_and(|keys| keys.len() == 1),
        "scoped snapshot does not declare exactly one subject head");
    let tasks: BTreeSet<&str> = declared.get("tasks").map(|keys| keys.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let steps: BTreeSet<&str> = declared.get("subject_steps").map(|keys| keys.iter().map(String::as_str).collect())
        .unwrap_or_default();
    for task in expected_tasks {
        ensure!(tasks.contains(task.task_id.to_string().as_str()),
            "declared read scope omits an expected task");
    }
    for step in expected_steps {
        ensure!(steps.contains(step.step_id.to_string().as_str()),
            "declared read scope omits an expected creator");
    }
    if !direct {
        // Without an owned range, the declared scope must be exactly the
        // caller's dependency set: no more rows, and no fewer.
        ensure!(tasks.len() == expected_tasks.len() && steps.len() == expected_steps.len(),
            "declared read scope differs from this action's dependencies");
    }
    let mut seen: BTreeSet<(&str, &str)> = BTreeSet::new();
    for row in rows {
        let keys = declared.get(row.table.as_str())
            .with_context(|| format!("scoped snapshot carries undeclared table {}", row.table))?;
        ensure!(keys.iter().any(|key| key == &row.key),
            "scoped snapshot carries a key outside its declared read scope");
        ensure!(seen.insert((row.table.as_str(), row.key.as_str())),
            "scoped snapshot repeats a row identity");
    }
    Ok(())
}

/// The scope a codec-4 root declares: the head row, every task the action
/// depends on and every creator step it reads. A direct completion adds the
/// tasks its target owns through `childless`, so the child-absence proof is
/// inside this declared scope rather than a scan of unrelated task history.
fn scope_tables(
    head: &SubjectBranchHead, expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
    child_keys: &[String],
) -> Vec<TouchedTable> {
    let mut tables: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    tables.entry("subject_branch_heads").or_default().push(head.agent_id.to_string());
    for task in expected_tasks { tables.entry("tasks").or_default().push(task.task_id.to_string()); }
    for step in expected_steps { tables.entry("subject_steps").or_default().push(step.step_id.to_string()); }
    for key in child_keys { tables.entry("tasks").or_default().push(key.clone()); }
    tables.into_iter().map(|(table, keys)| TouchedTable { table: table.into(), keys }).collect()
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

/// 快照捕获和准备事务必须用相同的身份与授权条件判定普通进展。
pub(crate) fn task_preparation_change(
    subject: EntityId, task: &TaskRecord, observed: &TaskRecord,
) -> Option<ShenkoError> {
    (observed.record_revision > task.record_revision
        && observed.record_schema_version == task.record_schema_version
        && observed.task_id == task.task_id && observed.agent_id == subject
        && observed.agent_id == task.agent_id && observed.task_revision == task.task_revision
        && observed.conversation_id == task.conversation_id && observed.owner == task.owner
        && observed.background == task.background && observed.kind == task.kind
        && observed.definition_version == task.definition_version
        && observed.implementation_ref == task.implementation_ref && observed.input_ref == task.input_ref
        && observed.created_by_step_id == task.created_by_step_id && observed.created_commit == task.created_commit)
        .then_some(ShenkoError::ControlPreparationChanged {
            subject_id: subject, record: ControlPreparationRecord::Task, record_id: task.task_id,
            expected_revision: task.record_revision.0, actual_revision: observed.record_revision.0,
        })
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
        drop(conn);
        self.cas.seal_object(&serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "kind": "store.control_step_commit_predecessor",
            "head": head,
            "previous_step": previous,
        }))?, "application/json", "commit-authority", "store-control-step-commit-predecessor", 1)
            .map(|sealed| sealed.object)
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
        self.prepare_control_predecessor_scoped(head, expected_tasks, expected_steps, None)
            .map_err(preparation_failure)
    }

    /// The same scoped predecessor for a direct native completion, whose
    /// read scope also contains every task the target owns: the child-absence
    /// proof is part of the action, not a scan of unrelated task history.
    pub(crate) fn prepare_control_predecessor_for_direct_native(
        &self, head: &SubjectBranchHead, expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
        target: EntityId,
    ) -> Result<ObjectRef, ShenkoError> {
        self.prepare_control_predecessor_scoped(head, expected_tasks, expected_steps, Some(target))
            .map_err(preparation_failure)
    }

    /// Freeze exactly the rows and CAS closure this action reads, in one
    /// SQLite snapshot, and publish them as immutable page trees.
    ///
    /// Neither this capture nor its inspection reads, hashes or materializes
    /// the rest of the object library: the proof this action orders is its own
    /// read scope, and its size follows the action, not the Store's history.
    /// The control log's index-prefix hash chain over each committed value
    /// remains the ordered chain of these roots.
    fn prepare_control_predecessor_scoped(
        &self, head: &SubjectBranchHead, expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
        childless: Option<EntityId>,
    ) -> Result<ObjectRef> {
        let _phase = crate::timing::Phase::bound("control.predecessor", crate::timing::Binding {
            subject_id: Some(head.agent_id), ..Default::default()
        });
        let scope = crate::timing::measure("control.delta_rows", || {
            self.control_delta_scope(head, expected_tasks, expected_steps, childless)
        })?;
        let ControlDeltaScope { mut manifest, declared_roots, external, child_keys, verified, optional } = scope;
        crate::timing::measure("control.validate", ||
            self.validate_control_delta_manifest(&manifest, &verified, head))?;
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
                if let Some(change) = task_preparation_change(head.agent_id, task, &observed) {
                    return Err(change.into());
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
        ensure!(inventory.len() == object_count, "scoped snapshot repeats an object identity");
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
        // Pending child references stay inside the graph builder; the
        // ordinary durable root seal follows the child barrier.
        Ok(self.cas.seal_graph_root("application/json", "commit-authority", ROOT_CODEC, DELTA_MAJOR, |graph| {
            let rows = std::mem::take(&mut manifest.rows).into_iter().map(|row| {
                Ok(Entry { key: format!("{}\u{1f}{}", row.table, row.key),
                    value: write_control_value(graph, &row, "store-control-row")? })
            }).collect::<Result<Vec<_>>>()?;
            manifest.objects.clear();
            let root = Predecessor {
                schema_version: DELTA_MAJOR, head: head.clone(), manifest,
                row_count, object_count, root_count, derivative_count,
                object_inventory: None, inventory: None,
                touched: Some(scope_tables(head, expected_tasks, expected_steps, &child_keys)),
                optional: Some(optional.into_iter().collect()),
                direct_target: childless,
                rows: write_control_tree(graph, "rows", rows, 0)?,
                roots: write_control_tree(graph, "roots", roots, 0)?,
                derivatives: write_control_tree(graph, "derivatives", Vec::<Entry>::new(), 0)?,
            };
            Ok(serde_json::to_vec(&root)?)
        })?.object)
    }

    /// Read exactly this action's rows in one SQLite snapshot, verify their
    /// CAS closure once, and name the scope they prove.
    ///
    /// Each key is a point query, so the read cost follows the action's own
    /// dependency set. The only statement that cannot be a point query is the
    /// owned range of a direct completion target, which is that action's own
    /// read scope and carries a declared limit.
    fn control_delta_scope(
        &self, head: &SubjectBranchHead, expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
        childless: Option<EntityId>,
    ) -> Result<ControlDeltaScope> {
        let _begin = crate::timing::Phase::new("sqlite.begin_immediate");
        let owned = crate::timing::measure("snapshot.installation_wait", || self.ledger.acquire_installation(false))?;
        drop(_begin);
        let mut conn = crate::timing::measure("sqlite.mutex_wait", || self.ledger.conn.lock());
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate).map_err(anyhow::Error::from)?;
        let paused: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM subject_branch_heads WHERE mode='paused')", [], |row| row.get(0),
        )?;
        ensure!(!paused, "control predecessor unavailable while a local subject boundary is paused");
        // The durable order of this capture, allocated inside the same read
        // snapshot as the rows it froze.
        let current: Option<i64> = tx.query_row(
            "SELECT sequence FROM cognition_export_order WHERE singleton=1", [], |row| row.get(0),
        ).optional()?;
        let snapshot_seq = current.unwrap_or(0).checked_add(1)
            .ok_or_else(|| anyhow!("cognition export order exhausted its durable integer range"))?;
        tx.execute(
            "INSERT INTO cognition_export_order(singleton,sequence) VALUES(1,?1)
             ON CONFLICT(singleton) DO UPDATE SET sequence=excluded.sequence",
            [snapshot_seq],
        )?;
        let snapshot_seq = u64::try_from(snapshot_seq)?;
        let scoped = |tx: &rusqlite::Transaction<'_>, table: &str, keys: &[String]| -> Result<Vec<CognitionRow>> {
            let spec = spec_for(table).with_context(|| format!("{table} is not a replicated table"))?;
            read_table_keys(tx, spec, keys)
        };
        let mut rows = scoped(&tx, "subject_branch_heads", &[head.agent_id.to_string()])?;
        rows.extend(scoped(&tx, "tasks",
            &expected_tasks.iter().map(|task| task.task_id.to_string()).collect::<Vec<_>>())?);
        let child_keys = match childless {
            Some(target) => {
                let mut keys: Vec<String> = tx.prepare_cached(
                    "SELECT task_id FROM tasks
                     WHERE json_extract(data,'$.owner.kind')='task'
                       AND json_extract(data,'$.owner.id')=?1 LIMIT ?2",
                )?.query_map(params![target.to_string(), CHILDLESS_TASK_LIMIT], |row| row.get::<_, String>(0))?
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                if keys.len() == CHILDLESS_TASK_LIMIT {
                    anyhow::bail!("direct completion target owns more than {CHILDLESS_TASK_LIMIT} tasks");
                }
                keys.sort();
                keys.dedup();
                let children = scoped(&tx, "tasks", &keys)?;
                rows.extend(children);
                keys
            }
            None => Vec::new(),
        };
        rows.extend(scoped(&tx, "subject_steps",
            &expected_steps.iter().map(|step| step.step_id.to_string()).collect::<Vec<_>>())?);
        let agent_id = crate::store::read_local_subject_id(&tx, self.ledger.ledger_id())?;
        let high_water: i64 = tx.query_row("SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |row| row.get(0))?;
        crate::timing::measure("sqlite.commit", || tx.commit())?;
        drop(conn);
        drop(owned);
        let (declared_roots, declared, external, _) =
            self.cognition_object_roots_detailed_filtered(&rows, |_| true);
        let verified = crate::timing::measure("snapshot.closure", || self.collect_closure_verified(&declared_roots, None))?;
        ensure!(verified.missing.is_empty(), "scoped snapshot object closure is incomplete");
        let mut manifest = CognitionManifest {
            schema: crate::cognition_archive::ARCHIVE_SCHEMA,
            fact_classes: crate::cognition::local_fact_classes(false),
            fingerprint: Digest::blake3(b""),
            source_ledger_id: self.ledger.ledger_id(),
            source_incarnation: self.capabilities.incarnation,
            source_snapshot_seq: snapshot_seq,
            agent_id,
            created_at: chrono::Utc::now(),
            high_water: LedgerSeq(high_water as u64),
            rows,
            derivatives: Vec::new(),
            objects: verified.objects,
            file_origins: Vec::new(),
            files: Vec::new(),
            git_history: None,
            gaps: Vec::new(),
        };
        manifest.fingerprint = crate::cognition::fingerprint_of_manifest(&manifest);
        Ok(ControlDeltaScope {
            manifest,
            declared_roots: declared,
            external,
            verified: verified.verified,
            optional: verified.optional.into_iter().collect(),
            child_keys,
        })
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

    /// The evidence for a chosen control action whose own envelope names its
    /// typed read scope. Recovery keeps the ordered-action error class: a
    /// refusal here is that action's conflict, not a malformed typed action.
    pub(crate) fn inspect_control_predecessor_for_recovery(
        &self, reference: &ObjectRef, admission: &CommitAdmission,
        expected_tasks: &[TaskRecord], expected_steps: &[SubjectStep],
    ) -> Result<ControlPredecessorEvidence, ShenkoError> {
        self.inspect_control_predecessor_inner(reference, admission, expected_tasks, expected_steps, None)
            .map_err(failure)
    }

    /// A typed action which narrows a shared read range must still prove that
    /// its exact source task/ancestor and creator reads belong to the admitted
    /// predecessor. This reads immutable evidence, never installs those rows.
    pub fn inspect_control_predecessor_for_admission(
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
        ensure!(reference.codec.name == ROOT_CODEC && matches!(reference.codec.major, 1..=DELTA_MAJOR)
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
            // A scoped root carries no frozen inventory: its row set is the
            // read scope, and the closure below is that scope's own closure.
            (DELTA_MAJOR, None, None) => None,
            _ => anyhow::bail!("snapshot inventory does not match its codec"),
        };
        let mut manifest = root.manifest;
        // A scoped root freezes the optional bare hints its closure followed,
        // so a publication that arrives after the seal cannot grow its proof.
        let optional = root.optional.as_ref().filter(|_| root.schema_version == DELTA_MAJOR)
            .map(|hints| {
                ensure!(hints.windows(2).all(|pair| pair[0] < pair[1]),
                    "scoped snapshot optional hint list is unordered");
                Ok::<_, anyhow::Error>(hints.iter().cloned().collect::<BTreeSet<_>>())
            }).transpose()?;
        // The sealed scope, not the caller, names the owned range this
        // action's child-absence proof reads; a caller that names a target
        // must name that same one.
        let declared_target = root.direct_target;
        ensure!(childless.is_none_or(|target| declared_target == Some(target)),
            "direct completion target differs from its sealed read scope");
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
                    let verified = self.collect_closure_verified(&roots, Some(inventory))?;
                    Ok((verified.objects, verified.missing, Some(verified.verified)))
                }
                Some(inventory) => {
                    let (objects, missing) = self.collect_closure_in_inventory(&roots, inventory)?;
                    Ok((objects, missing, None))
                }
                None if root.schema_version == DELTA_MAJOR => {
                    // A scoped root declares no inventory: the action's own
                    // rows are its whole read scope, verified in one pass
                    // under the optional bare hints it froze.
                    let verified = self.collect_closure_verified(&roots, optional.as_ref())?;
                    Ok((verified.objects, verified.missing, Some(verified.verified)))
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
            Some(verified) if root.schema_version == DELTA_MAJOR
                => self.validate_control_delta_manifest(&manifest, verified, &root.head),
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
        if let Some(scope) = root.touched.as_ref().filter(|_| root.schema_version == DELTA_MAJOR) {
            ensure!(optional.is_some(), "scoped snapshot omits its frozen optional hints");
            ensure_scoped_tables(scope, &manifest.rows, expected_tasks, expected_steps, declared_target.is_some())?;
        } else {
            ensure!(root.schema_version != DELTA_MAJOR, "scoped snapshot omits its declared read scope");
        }
        if let Some(task_id) = declared_target {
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

impl Store {
    /// Remove the inventory pages below one codec-3 root, children first, so
    /// that an interrupted pass finds what is left from the same root. Only
    /// pages reached through its typed references are touched. Returns whether
    /// the walk finished; pages other roots already released count as done.
    pub(crate) fn release_inventory(
        &self, root: &ObjectRef, stopped: &dyn Fn() -> bool, released: &mut u64,
    ) -> Result<bool> {
        if !self.cas.object_exists(&root.digest) { return Ok(true); }
        let bytes = self.cas.read_object(&root.digest)?;
        match unretained_inventory(root, &bytes) {
            Some(inventory) => self.release_inventory_page(&inventory, 0, stopped, released),
            None => Ok(true),
        }
    }

    fn release_inventory_page(
        &self, reference: &ObjectRef, depth: usize, stopped: &dyn Fn() -> bool, released: &mut u64,
    ) -> Result<bool> {
        if stopped() { return Ok(false); }
        if !self.cas.object_exists(&reference.digest) { return Ok(true); }
        let page: Page<Digest> = self.read_control_value(reference, PAGE_CODEC)?;
        ensure!(page.schema_version == 1 && page.kind == INVENTORY_KIND && depth <= 64, "not an inventory page");
        for edge in &page.children {
            if !self.release_inventory_page(&edge.child, depth + 1, stopped, released)? { return Ok(false); }
        }
        self.cas.unlink_plain(&reference.digest)?;
        *released += 1;
        // Leave the disk to the running subject.
        if released.is_multiple_of(64) { std::thread::sleep(std::time::Duration::from_millis(2)); }
        Ok(true)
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
    use shenko_types::{
        authority::CommitAdmission,
        commit::CommitRef,
        ids::{BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration},
        subject::{GenesisRef, SubjectMode},
    };

    fn fixture(
        store: &Store, label: &str,
    ) -> Result<(EntityId, SubjectBranchHead, TaskRecord, EntityId)> {
        let agent = EntityId::new();
        let branch = BranchId::new();
        let root_task = EntityId::new();
        let first_step = EntityId::new();
        let genesis_id = EntityId::new();
        let genesis_commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq(0));
        let dummy_ref = store
            .cas
            .seal_object(label.as_bytes(), "text/plain", "genesis", "raw", 1)?
            .object;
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
            expected_parent_commit: genesis_commit,
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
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
        let (head, _) = store.load_subject(agent)?;
        let task = store.get_task(root_task)?.context("subject root task missing")?;
        Ok((agent, head, task, first_step))
    }

    fn admission(
        _store: &Store, head: &SubjectBranchHead, payload_ref: ObjectRef,
    ) -> Result<CommitAdmission> {
        Ok(CommitAdmission {
            schema_version: 1,
            subject_id: head.agent_id,
            branch_id: head.branch_id.clone(),
            conflict_key: "test/predecessor".into(),
            conflict_aliases: vec![],
            required_unconsumed: vec![],
            action_id: EntityId::new(),
            expected_parent: Some(head.committed_at),
            expected_head_revision: Some(head.record_revision),
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            operation_id: None,
            attempt_id: None,
            payload_ref,
        })
    }

    /// A codec 1/2/3 root written by an older build is still inspected
    /// through its own reader, so persisted predecessors stay recoverable
    /// after this change. The test re-seals a real whole-library manifest in
    /// each legacy codec exactly as the former writer did: it is the readers,
    /// not the writers, that must survive.
    #[test]
    fn legacy_predecessor_codecs_one_two_and_three_still_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("pred.db"), dir.path().join("cas"))?;
        let (agent, head, task, _) = fixture(&store, "legacy codecs")?;
        let export = store.export_cognition(&crate::cognition::CognitionSnapshotOptions::default())?;
        let admission = admission(&store, &head, export_reference(&store, &export)?)?;
        let frozen = legacy_root(&store, &export, PAGED_INVENTORY_MAJOR, &head)?;
        let evidence = store.inspect_control_predecessor(&frozen, &admission)?;
        assert!(evidence.original_source);
        assert_eq!(evidence.source_ledger_id, store.ledger.ledger_id());

        // Codec 2 freezes the same membership inline; codec 1 discovers it live.
        let inline = legacy_root(&store, &export, 2, &head)?;
        assert!(store.inspect_control_predecessor(&inline, &admission)?.original_source);
        let live = legacy_root(&store, &export, 1, &head)?;
        assert!(store.inspect_control_predecessor(&live, &admission)?.original_source);

        // A codec-3 root whose paged inventory omits an object is refused:
        // the frozen membership is part of the legacy proof.
        let mut reduced = export.manifest.objects.clone();
        reduced.pop();
        let reference = store.cas.seal_graph_root(
            "application/json", "commit-authority", ROOT_CODEC, PAGED_INVENTORY_MAJOR,
            |graph| {
                let manifest = &export.manifest;
                Ok(serde_json::to_vec(&Predecessor {
                    schema_version: PAGED_INVENTORY_MAJOR,
                    head: head.clone(),
                    manifest: CognitionManifest {
                        rows: Vec::new(),
                        objects: Vec::new(),
                        derivatives: Vec::new(),
                        ..manifest.clone()
                    },
                    row_count: manifest.rows.len(),
                    object_count: reduced.len(),
                    object_inventory: None,
                    inventory: Some(write_control_tree(graph, INVENTORY_KIND,
                        reduced.iter().map(|object| object.digest.clone()).collect::<Vec<Digest>>(), 0)?),
                    root_count: manifest.rows.len(),
                    derivative_count: 0,
                    touched: None,
                    optional: None,
                    direct_target: None,
                    rows: write_control_value(graph, &manifest.rows, "rows")?,
                    roots: write_control_value(graph, &manifest.rows, "roots")?,
                    derivatives: write_control_value(graph, &manifest.derivatives, "derivatives")?,
                })?)
            },
        )?.object;
        assert!(store.inspect_control_predecessor(&reference, &admission).is_err(),
            "a codec-3 inventory that omits a closure object must be refused");
        let _ = (agent, task);
        Ok(())
    }

    /// A direct completion's scope carries every task its target owns, so the
    /// child-absence proof is the action's own read scope rather than a scan
    /// of unrelated task history.
    #[test]
    fn direct_native_predecessor_scope_holds_owned_tasks() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("direct.db"), dir.path().join("cas"))?;
        let (_, head, root_task, _first_step) = fixture(&store, "direct scope")?;
        let creator = store.load_subject(head.agent_id)?.1;
        // A direct completion target is an ordinary child of the subject
        // root: that is the ownership the production direct-native path
        // admits, and its owned range is this action's read scope.
        let target_id = EntityId::new();
        let target = admit_native(&store, &head, &root_task, target_id,
            "direct_target".into(), shenko_types::task::TaskOwner::Task { id: root_task.task_id }, false)?;
        let owned_id = EntityId::new();
        let _ = admit_native(&store, &head, &root_task, owned_id,
            "owned_child".into(), shenko_types::task::TaskOwner::Task { id: target_id }, true)?;

        let predecessor = store.prepare_control_predecessor_for_direct_native(
            &head, &[target.clone(), root_task.clone()], std::slice::from_ref(&creator), target_id)?;
        let admission = admission(&store, &head, predecessor.clone())?;
        let evidence = store.inspect_direct_native_predecessor(
            &predecessor, &admission, &[target, root_task], &[creator], Some(target_id),
        )?;
        assert!(evidence.original_source);
        let mut root: Predecessor =
            serde_json::from_slice(&store.cas.read_object(&predecessor.digest)?)?;
        let touched = root.touched.take().context("a scoped root declares its read scope")?;
        let owned_keys: Vec<&str> = touched
            .iter()
            .find(|table| table.table == "tasks")
            .context("owned tasks are part of the declared scope")?
            .keys
            .iter()
            .map(String::as_str)
            .collect();
        // The child-absence proof reads the target's owned range, and the
        // target's own row travels as this action's expected task: neither
        // one may be added twice, or one row identity would be frozen twice.
        assert!(owned_keys.iter().any(|key| *key == owned_id.to_string()),
            "the target's owned task must be inside the predecessor's read scope");
        assert!(owned_keys.iter().any(|key| *key == target_id.to_string()),
            "the completion target itself belongs to the action's read scope");
        Ok(())
    }

    /// Admit one native task through the real task ledger the dispatcher
    /// scans, returning the committed record the scope then freezes.
    fn admit_native(
        store: &Store, head: &SubjectBranchHead, parent: &TaskRecord, task_id: EntityId,
        kind: String, owner: shenko_types::task::TaskOwner, background: bool,
    ) -> Result<TaskRecord> {
        // A frozen input object, native memos and a complete inbox envelope:
        // this is the record shape the ordinary admission contract accepts.
        let input_ref = store.cas.seal_object(
            &serde_json::to_vec(&serde_json::json!({"task_id": task_id}))?,
            "application/json", "fixture", "native-scope-input", 1,
        )?.object;
        let mut task = parent.clone();
        task.task_id = task_id;
        task.kind = kind;
        task.owner = owner;
        task.background = background;
        task.input_ref = input_ref;
        task.memos = serde_json::Map::from_iter([
            ("intent_id".into(), serde_json::json!(task_id)),
            (crate::child::NATIVE_INPUT.into(), serde_json::json!("object")),
        ]);
        task.created_commit = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        task.updated_commit = task.created_commit;
        let event = shenko_types::inbox::InboxEvent {
            event_id: EntityId::new(),
            kind: shenko_types::inbox::InboxEventKind::SystemEvent,
            payload: serde_json::json!({ "task_id": task_id }),
            created_at: chrono::Utc::now(),
            source: "native-scope-fixture".into(),
        };
        store.admit_native_task(&task, &shenko_types::store::RawInboxEvent {
            event_id: event.event_id,
            agent_id: head.agent_id,
            source: event.source.clone(),
            kind: "system_event".into(),
            payload_json: serde_json::to_string(&event)?,
            received_at_ms: event.created_at.timestamp_millis(),
        })?;
        store.get_task(task_id)?.context("admitted native task missing")
    }

    /// The typed reference a legacy root's own admission payloads name.
/// A settled installation loses the pages and keeps everything else readable.
    #[test]
    fn the_backlog_pass_drops_inventories_and_compacts_large_records() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("pred.db"), dir.path().join("cas"))?;
        let (_, head, _, _) = fixture(&store, "backlog")?;
        let export = store.export_cognition(&crate::cognition::CognitionSnapshotOptions::default())?;
        let root = legacy_root(&store, &export, PAGED_INVENTORY_MAJOR, &head)?;
        let sealed: Predecessor = serde_json::from_slice(&store.cas.read_object(&root.digest)?)?;
        let inventory = sealed.inventory.context("codec 3 has an inventory")?;
        let closure = crate::roots::object_closure(&store.cas, vec![root.clone()]);
        assert!(closure.missing.is_empty() && !closure.digests.contains(&inventory.digest));

        // What an older version left: whole plans and a program file.
        let plan = |n: usize| serde_json::to_vec(&serde_json::json!({
            "schema_version": 17, "step": n, "text": Digest::blake3(b"plan").0.repeat(2000)}));
        let mut elf = b"\x7fELF".to_vec();
        elf.resize(40 * 1024 * 1024, 7);
        let mut plain = vec![(Digest::blake3(&elf), elf)];
        for n in 0..5 { let bytes = plan(n)?; plain.push((Digest::blake3(&bytes), bytes)); }
        for (_, bytes) in &plain {
            store.cas.seal_object(bytes, "application/octet-stream", "older", "plain", 1)?;
        }

        // An action names the root; a page nobody's root names stays, even
        // though it reads exactly like one.
        let payload = store.cas.seal_object(&serde_json::to_vec(&serde_json::json!({"predecessor_ref": root}))?,
            "application/json", "commit-authority", "commit-admission", 1)?.object;
        let action = admission(&store, &head, payload)?;
        let lookalike = store.cas.seal_object(&serde_json::to_vec(&Page::<Digest> { schema_version: 1,
            kind: INVENTORY_KIND.into(), entries: vec![Digest::blake3(b"captured")], children: vec![] })?,
            "application/json", "test", "captured", 1)?.object;
        store.ledger.conn.lock().execute(
            "INSERT INTO control_prepared_transitions VALUES(?1,'d',?2,'{}','{}')",
            rusqlite::params![action.action_id.to_string(), serde_json::to_string(&action)?])?;
        let unfinished = store.convert_stored_objects(&|| false)?.context("unfinished action")?;
        assert!(unfinished.inventories_in_use && !unfinished.complete && unfinished.released_pages == 0);
        assert!(store.cas.object_exists(&inventory.digest));
        store.ledger.conn.lock().execute("INSERT INTO control_materializations VALUES('k',?1,?2,1)",
            rusqlite::params![action.action_id.to_string(), serde_json::json!({"admission": action}).to_string()])?;

        assert!(!store.convert_stored_objects(&|| true)?.context("stopped pass")?.complete);
        let report = store.convert_stored_objects(&|| false)?.context("first pass")?;
        assert!(report.complete && report.released_pages > 0, "{report:?}");
        assert_eq!(unfinished.converted, 6, "{unfinished:?}");
        assert!(unfinished.bytes_after * 50 < unfinished.bytes_before, "{unfinished:?}");
        assert!(store.cas.object_exists(&lookalike.digest));
        assert!(!store.cas.object_exists(&inventory.digest));
        assert!(crate::roots::object_closure(&store.cas, vec![root]).missing.is_empty());
        for (digest, bytes) in &plain {
            assert!(store.cas.readmit_existing(digest, bytes.len() as u64)?);
            assert_eq!(&store.cas.read_object(digest)?, bytes);
        }
        assert_eq!(store.convert_stored_objects(&|| false)?, None, "the pass runs once");
        Ok(())
    }

        fn export_reference(store: &Store, export: &crate::cognition::CognitionExport) -> Result<ObjectRef> {
        let manifest = &export.manifest;
        let mut roots = BTreeMap::new();
        let inventory: BTreeSet<Digest> =
            manifest.objects.iter().map(|object| object.digest.clone()).collect();
        let (declared_roots, declared, external, _) =
            store.cognition_object_roots_detailed_filtered(&manifest.rows, |_| true);
        for mut reference in store.roots_in_inventory(declared_roots, external, &inventory) {
            reference.locator.clear();
            let key = Digest::blake3(&serde_json::to_vec(&reference)?).0;
            roots.insert(key.clone(), Entry { key, value: reference });
        }
        let _ = declared;
        Ok(store.cas.seal_object(
            &serde_json::to_vec(&serde_json::json!({"roots": roots.len()}))?,
            "application/json",
            "commit-authority",
            "legacy-admission-payload",
            1,
        )?.object)
    }

    /// Seal one legacy scoped-root codec over a real whole-library manifest,
    /// copying the former writer's layout exactly.
    fn legacy_root(
        store: &Store, export: &crate::cognition::CognitionExport, codec: u32, head: &SubjectBranchHead,
    ) -> Result<ObjectRef> {
        let manifest = export.manifest.clone();
        let mut frozen = manifest.clone();
        frozen.rows.clear();
        frozen.objects.clear();
        frozen.derivatives.clear();
        let inventory: Vec<Digest> =
            manifest.objects.iter().map(|object| object.digest.clone()).collect();
        Ok(store.cas.seal_graph_root(
            "application/json", "commit-authority", ROOT_CODEC, codec,
            |graph| {
                let rows = manifest.rows.iter().map(|row| {
                    Ok(Entry { key: format!("{}\u{1f}{}", row.table, row.key),
                        value: write_control_value(graph, row, "store-control-row")? })
                }).collect::<Result<Vec<_>>>()?;
                let derivatives = manifest.derivatives.iter().map(|frame| {
                    Ok(Entry { key: format!("{}\u{1f}{}", frame.window_id, frame.idx),
                        value: write_control_value(graph, frame, "store-control-derivative")? })
                }).collect::<Result<Vec<_>>>()?;
                let mut roots = BTreeMap::new();
                let set: BTreeSet<Digest> = inventory.iter().cloned().collect();
                let (declared_roots, _declared, external, _) =
                    store.cognition_object_roots_detailed_filtered(&manifest.rows, |_| true);
                for mut reference in store.roots_in_inventory(declared_roots, external, &set) {
                    reference.locator.clear();
                    let key = Digest::blake3(&serde_json::to_vec(&reference)?).0;
                    roots.insert(key.clone(), Entry { key, value: reference });
                }
                let roots = roots.into_values().collect::<Vec<_>>();
                let root = Predecessor {
                    schema_version: codec,
                    head: head.clone(),
                    manifest: frozen,
                    row_count: rows.len(),
                    object_count: inventory.len(),
                    object_inventory: if codec == 2 { Some(inventory.clone()) } else { None },
                    inventory: if codec == PAGED_INVENTORY_MAJOR {
                        Some(write_control_tree(graph, INVENTORY_KIND, inventory.clone(), 0)?)
                    } else {
                        None
                    },
                    root_count: roots.len(),
                    derivative_count: derivatives.len(),
                    touched: None,
                    optional: None,
                    direct_target: None,
                    rows: write_control_tree(graph, "rows", rows, 0)?,
                    roots: write_control_tree(graph, "roots", roots, 0)?,
                    derivatives: write_control_tree(graph, "derivatives", derivatives, 0)?,
                };
                Ok(serde_json::to_vec(&root)?)
            },
        )?.object)
    }

    /// Single-pass `prepare_control_predecessor`, `inspect_control_predecessor`,
    /// and `admission_objects` must all keep full disk-byte CAS verification
    /// (catching in-place corruption) and refuse a tampered scoped
    /// `Predecessor` that omits a root declared by its row scope. A codec-3
    /// root keeps its own reader: it is still inspected with its paged
    /// inventory, unchanged, as legacy data.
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
        // Seal a JSON object and an opaque artifact the action itself reads,
        // reached from the root task row that declares them.
        let child_bytes = b"opaque-payload-for-integrity-check";
        let child_ref = store.cas.seal_object(child_bytes, "application/octet-stream", "test", "raw", 1)?.object;
        let parent_json = serde_json::to_vec(&serde_json::json!({"nested_ref": child_ref}))?;
        let parent_ref = store.cas.seal_object(&parent_json, "application/json", "test", "nested", 1)?.object;
        let mut root_task_rec = TaskRecord::subject_root(root_task, agent, dummy_ref, genesis_commit);
        root_task_rec.input_ref = parent_ref.clone();
        store.initialize_genesis_with(&genesis, &head, &step, &root_task_rec, None)?;

        let (head, _) = store.load_subject(agent)?;
        let root_task_rec = store.get_task(root_task)?.context("subject root task missing")?;
        let pred_ref = store.prepare_control_predecessor_for_admission(&head, &[root_task_rec], &[])?;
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
        let root_task_rec = store.get_task(root_task)?.context("subject root task missing")?;
        let evidence = store.inspect_control_predecessor_for_admission(
            &pred_ref, &admission, &[root_task_rec], &[],
        )?;
        assert!(evidence.original_source);

        let shipped = store.admission_objects(&pred_ref)?;
        assert!(shipped.iter().any(|obj| obj.reference.digest == child_ref.digest && obj.bytes == child_bytes));
        // A receiver that holds everything but the child gets only the child.
        let held: std::collections::HashSet<Digest> = shipped.iter().map(|obj| obj.reference.digest.clone())
            .filter(|digest| *digest != child_ref.digest).collect();
        let increment = store.admission_objects_excluding(&pred_ref, &held)?;
        assert_eq!(increment.len(), 1);
        assert_eq!((&increment[0].reference.digest, increment[0].bytes.as_slice()), (&child_ref.digest, &child_bytes[..]));
        let all: std::collections::HashSet<Digest> = shipped.iter().map(|obj| obj.reference.digest.clone()).collect();
        assert!(store.admission_objects_excluding(&pred_ref, &all)?.is_empty());

        // Tampered Predecessor that drops `parent_ref` from `root.roots` (and
        // its inventory) while `manifest.rows` still declares it must be refused!
        let task_row = store.get_task(root_task)?.context("subject root task missing")?;
        let mut tampered: Predecessor = serde_json::from_slice(&store.cas.read_object(&pred_ref.digest)?)?;
        let kept_roots: Vec<Entry> = store
            .read_control_tree::<Entry>("roots", &tampered.roots, tampered.root_count)?
            .into_iter()
            .filter(|entry| entry.value.digest != parent_ref.digest)
            .collect();
        tampered.root_count = kept_roots.len();
        // The inventory is absent in a scoped root; omit the declared root and
        // let the row-scope check refuse the reduction.
        let tampered_ref = store.cas.seal_graph_root("application/json", "commit-authority", ROOT_CODEC, DELTA_MAJOR, |graph| {
            tampered.roots = write_control_tree(graph, "roots", kept_roots, 0)?;
            tampered.derivatives = write_control_tree(graph, "derivatives", Vec::<Entry>::new(), 0)?;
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
        assert!(store.admission_objects_excluding(&pred_ref, &all).is_err(), "held objects are still verified");
        assert!(store.inspect_control_predecessor(&pred_ref, &admission).is_err(), "inspect must catch on-disk corruption");
        assert!(store.prepare_control_predecessor_for_admission(&head, &[task_row], &[]).is_err(),
            "prepare must catch on-disk corruption");
        Ok(())
    }

    /// Realistic confirmation through the actual capture path: N ordered-action
    /// predecessors that freeze an unchanged read scope differ only in transfer
    /// bookkeeping (source snapshot order, wall clock, high water) and must
    /// merge into one canonical root, keeping the CAS bounded instead of
    /// growing one root plus its tree per capture. An unrelated committed task
    /// lands between captures so the ledger watermark genuinely advances, the
    /// shape of the production writer rather than a frozen one.
    #[test]
    fn eager_dedup_bounds_cas_growth_for_repeated_unchanged_captures() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let cas_dir = dir.path().join("cas");
        let store = Store::open(dir.path().join("dedup.db"), cas_dir.clone())?;
        let (_agent, head, root_task, _first_step) = fixture(&store, "dedup-growth")?;
        const CAPTURES: usize = 30;
        let mut digests = Vec::with_capacity(CAPTURES);
        for i in 0..CAPTURES {
            if i > 0 {
                // Advance the ledger watermark with one unrelated committed
                // task between captures, exactly as an unrelated ingress or
                // heartbeat commit would: the frozen read scope is unchanged,
                // but MAX(seq) - and so the capture's high_water - moves.
                admit_native(&store, &head, &root_task, EntityId::new(),
                    "unrelated_ledger_write".into(),
                    shenko_types::task::TaskOwner::Conversation { id: EntityId::new() },
                    false)?;
            }
            let reference = store.prepare_control_predecessor_for_admission(
                &head, std::slice::from_ref(&root_task), &[])?;
            digests.push(reference.digest);
        }
        assert!(digests.windows(2).all(|pair| pair[0] == pair[1]),
            "repeated unchanged-scope captures must merge into one canonical digest");
        let (files, _bytes) = cas_directory_stats(&cas_dir)?;
        // Each unrelated task admission seals exactly one distinct input
        // object; those are the meaningless events that legitimately
        // accumulate. The captures themselves must merge into one bounded
        // predecessor closure instead of adding a root and its tree per
        // iteration.
        let unrelated_task_inputs = CAPTURES - 1;
        let predecessor_files = files.saturating_sub(unrelated_task_inputs);
        assert!(predecessor_files < CAPTURES,
            "CAS must stay bounded under repeated captures: {predecessor_files} \
             predecessor files beyond {unrelated_task_inputs} unrelated task inputs");
        Ok(())
    }

    fn cas_directory_stats(dir: &std::path::Path) -> Result<(usize, u64)> {
        let mut files = 0;
        let mut bytes = 0;
        let mut stack = vec![dir.to_path_buf()];
        while let Some(path) = stack.pop() {
            for entry in std::fs::read_dir(path)? {
                let entry = entry?;
                let path = entry.path();
                let metadata = std::fs::metadata(&path)?;
                if metadata.is_dir() {
                    stack.push(path);
                } else {
                    files += 1;
                    bytes += metadata.len();
                }
            }
        }
        Ok((files, bytes))
    }
}
