//! Task execution/delivery conflict closures and dependent-consumer refusal.
//!
//! A rejected task cannot survive through staged input, a sealed S0 or a context
//! window. These checks run inside the import transaction without rewriting it.

use std::collections::{BTreeSet, HashMap, HashSet};

use anyhow::{Context, Result, bail};
use rusqlite::{OptionalExtension, Transaction};

use shenko_types::ids::{EntityId, LedgerSeq};
use shenko_types::object::Digest;

use crate::cognition_archive::{CognitionDerivative, CognitionManifest, CognitionRow};
use crate::receipt_admission::EvidenceReceiptConflict;
use crate::store::Store;

use super::peers::{record_conflict, record_origin};
use super::reconcile::{RecoveryFactOutcome, apply_recovery_fact};
use super::rows::{TABLES, effective_row, memory_row_value, read_existing, rows_equivalent, spec_for};
use super::{CognitionApplyOutcome, CognitionConflict, db};

fn task_row_json(row: &CognitionRow) -> Option<serde_json::Value> {
    row.value("data").and_then(|data| serde_json::from_str(data).ok())
}

/// The exact task-owned event shapes produced by native T2 / Playground.
/// No recursive keyword search: an arbitrary message mentioning a task id
/// must remain an independent observation.
fn task_delivery_owner(event: &serde_json::Value) -> Option<String> {
    let source = event.get("source")?.as_str()?;
    let payload = event.get("payload")?;
    if (source == "native-child" && event.get("kind")?.as_str()? == "task_result")
        || source == "playground"
    {
        payload.get("task_id")?.as_str().map(str::to_owned)
    } else { None }
}

/// Complete task execution AND delivery facts form one conflict unit.
/// Parentless executions are rejected, never grafted onto a local task merely
/// because its deterministic id happens to match. Pending and already-staged
/// T2 text is applied inside the same savepoint as the original sealed input.
pub(super) fn apply_task_closures<'a>(
    tx: &Transaction<'_>,
    rows: &[&'a CognitionRow],
    peer_id: EntityId,
    seq: LedgerSeq,
    manifest: &CognitionManifest,
    local_control_handover: bool,
) -> Result<(
    CognitionApplyOutcome,
    HashSet<(&'a str, &'a str)>,
    HashSet<(&'a str, &'a str)>,
    HashSet<String>,
)> {
    fn add<'a>(
        groups: &mut HashMap<String, Vec<&'a CognitionRow>>,
        owned: &mut HashSet<(&'a str, &'a str)>, row: &'a CognitionRow, task: Option<String>,
    ) -> String {
        let task = task.unwrap_or_else(|| format!("unbound/{}/{}", row.table, row.key));
        groups.entry(task.clone()).or_default().push(row);
        owned.insert((row.table.as_str(), row.key.as_str()));
        task
    }
    let task_spec = spec_for("tasks").expect("task table is registered");
    let tasks: HashMap<&str, &CognitionRow> = rows.iter().copied().filter(|r| r.table == "tasks")
        .map(|row| (row.key.as_str(), row)).collect();
    let mut groups = HashMap::new();
    let mut owned = HashSet::new();
    for row in tasks.values().copied() {
        add(&mut groups, &mut owned, row, Some(row.key.clone()));
    }
    let mut operation_owners = HashMap::new();
    for row in rows.iter().copied().filter(|row| row.table == "operations") {
        let owner = task_row_json(row).and_then(|data| data.get("task_id")?.as_str().map(str::to_owned));
        let task = add(&mut groups, &mut owned, row, owner);
        operation_owners.insert(row.key.as_str(), task);
    }
    let mut receipt_owners = HashMap::new();
    for row in rows.iter().copied().filter(|row| matches!(row.table.as_str(), "attempts" | "evidence_receipts" | "task_results")) {
        let task = if row.table == "task_results" {
            row.value("task_id").map(str::to_owned)
        } else {
            row.value("operation_id").and_then(|id| operation_owners.get(id)).cloned()
        };
        let owner = add(&mut groups, &mut owned, row, task);
        if row.table == "evidence_receipts" {
            receipt_owners.insert(row.key.as_str(), owner);
        }
    }
    let mut links: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows.iter().copied().filter(|row| row.table == "evidence_receipt_conflicts") {
        let imported: EvidenceReceiptConflict = serde_json::from_str(row.value("data").context("refused evidence data missing")?)?;
        let local: Option<String> = tx.query_row("SELECT data FROM evidence_receipt_conflicts WHERE conflict_id=?1",
            [&row.key], |row| row.get(0)).optional().map_err(db)?;
        let local: Option<EvidenceReceiptConflict> = local.as_deref().map(serde_json::from_str).transpose()?;
        let mut parents = BTreeSet::new();
        // The refused original and the receipt it contradicted can belong to
        // different operations. Connect both actual task units when present.
        for conflict in std::iter::once(&imported).chain(local.as_ref()) {
            if let Some(owner) = conflict.operation_id.and_then(|id| operation_owners.get(id.to_string().as_str())) {
                parents.insert(owner);
            }
            for receipt in [conflict.receipt_id, conflict.original_receipt_id] {
                if let Some(owner) = receipt_owners.get(receipt.to_string().as_str()) {
                    parents.insert(owner);
                }
            }
        }
        let owner = add(&mut groups, &mut owned, row, parents.first().map(|task| (*task).clone()));
        for other in parents.into_iter().filter(|task| **task != owner) {
            links.entry(owner.clone()).or_default().push(other.clone());
            links.entry(other.clone()).or_default().push(owner.clone());
        }
    }
    let mut event_owners = HashMap::new();
    for row in rows.iter().copied().filter(|row| row.table == "inbox_events") {
        let data = task_row_json(row);
        let native = row.value("kind") == Some("task_result") && row.value("source") == Some("native-child");
        let task = if native {
            data.as_ref().and_then(|value| value.get("task_id")?.as_str().map(str::to_owned))
        } else { data.as_ref().and_then(task_delivery_owner) };
        if native || task.is_some() {
            let task = add(&mut groups, &mut owned, row, task);
            event_owners.insert(row.key.as_str(), task);
        }
    }
    let mut raw_owners = HashMap::new();
    let mut invalid_groups = HashSet::new();
    for row in rows.iter().copied().filter(|row| row.table == "session_events") {
        let data = task_row_json(row);
        let original = data.as_ref().and_then(|data| data.get("inbox_event"));
        let task = original.and_then(task_delivery_owner);
        let native = original.is_some_and(|event| event.get("source").and_then(serde_json::Value::as_str) == Some("native-child")
            && event.get("kind").and_then(serde_json::Value::as_str) == Some("task_result"));
        if native || task.is_some() {
            let task = add(&mut groups, &mut owned, row, task);
            let source = original.and_then(|event| event.get("event_id")).and_then(serde_json::Value::as_str).map(str::to_owned);
            raw_owners.insert(row.key.as_str(), (task, source));
        }
    }
    for row in rows.iter().copied().filter(|row| row.table == "subject_raw_inputs") {
        let raw = row.value("raw_event_id").and_then(|id| raw_owners.get(id));
        let event = row.value("source_event_id").and_then(|id| event_owners.get(id));
        if raw.is_some() || event.is_some() {
            let task = raw.map(|(task, _)| task.clone()).or_else(|| event.cloned());
            let task = add(&mut groups, &mut owned, row, task);
            if raw.is_none_or(|(_, source)| source.as_deref() != row.value("source_event_id"))
                || event.is_some_and(|owner| owner != &task)
            {
                invalid_groups.insert(task);
                if let Some(owner) = event { invalid_groups.insert(owner.clone()); }
            }
        }
    }
    // Reject an orphan execution even if refused evidence connects it to a
    // separate task with a valid parent. Foreign receipts grant no execution.
    for (owner, group) in &groups {
        if !tasks.contains_key(owner.as_str())
            && group.iter().any(|row| !matches!(row.table.as_str(), "evidence_receipts" | "evidence_receipt_conflicts"))
        {
            invalid_groups.insert(owner.clone());
        }
    }
    while let Some(key) = links.keys().min().cloned() {
        let mut pending = links.remove(&key).context("linked task edges missing")?;
        let mut rejected_part = invalid_groups.contains(&key);
        let mut group = groups.remove(&key).context("linked task unit missing")?;
        while let Some(linked) = pending.pop() {
            if let Some(neighbors) = links.remove(&linked) {
                pending.extend(neighbors);
                group.append(&mut groups.remove(&linked).context("linked task unit missing")?);
                rejected_part |= invalid_groups.contains(&linked);
            }
        }
        groups.insert(key.clone(), group);
        if rejected_part { invalid_groups.insert(key); }
    }

    let mut outcome = CognitionApplyOutcome::default();
    let mut rejected = HashSet::new();
    let mut rejected_ids = HashSet::new();
    for (task_id, mut group) in groups {
        let mut conflict = invalid_groups.contains(&task_id);
        let mut preserved_tasks = HashSet::new();
        for parent in group.iter().copied().filter(|row| row.table == "tasks") {
            // An immutable action input cannot change, even if the nil-peer
            // baseline happens to match the local record from another source.
            if let Some(local) = read_existing(tx, task_spec, parent)? {
                // A same-installation copy already holds this task. Confirm it
                // verbatim so peer parking cannot manufacture a divergence.
                if local_control_handover && rows_equivalent(task_spec, &local, &parent.values) {
                    preserved_tasks.insert(parent.key.as_str());
                }
                let local = memory_row_value(&local, "data").and_then(|data| serde_json::from_str::<serde_json::Value>(data).ok());
                let incoming = task_row_json(parent);
                if local.as_ref().is_some_and(|data| data["kind"] == "playground.backend")
                    || incoming.as_ref().is_some_and(|data| data["kind"] == "playground.backend")
                {
                    conflict |= match (&local, &incoming) {
                        (Some(local), Some(incoming)) => ["task_id", "agent_id", "kind", "definition_version"].iter()
                            .any(|key| local.get(*key) != incoming.get(*key))
                            || ["digest", "bytes"].iter().any(|key|
                                local.get("input_ref").and_then(|input| input.get(*key))
                                    != incoming.get("input_ref").and_then(|input| input.get(*key))),
                        _ => true,
                    };
                }
            }
        }
        // The same fixed SQL identifier is reused only after RELEASE. UUIDs
        // are data, never interpolated into SQLite identifiers.
        tx.execute("SAVEPOINT task_closure", []).map_err(db)?;
        let mut part = CognitionApplyOutcome::default();
        group.sort_by_key(|row| TABLES.iter().position(|spec| spec.name == row.table));
        if !conflict {
            for row in &group {
                let spec = spec_for(&row.table).context("unregistered task recovery table")?;
                let effective = if row.table == "tasks" && preserved_tasks.contains(row.key.as_str()) {
                    std::borrow::Cow::Borrowed(*row)
                } else {
                    std::borrow::Cow::Owned(effective_row(row, spec)?)
                };
                match apply_recovery_fact(tx, spec, &effective, peer_id, seq)? {
                    RecoveryFactOutcome::Conflict => { conflict = true; break; }
                    RecoveryFactOutcome::Inserted => part.inserted += 1,
                    RecoveryFactOutcome::Updated => part.updated += 1,
                    RecoveryFactOutcome::Unchanged => { part.unchanged += 1; continue; }
                }
                record_origin(tx, spec, &effective, peer_id, &manifest.fingerprint, manifest.source_ledger_id)?;
            }
        }
        if conflict { tx.execute("ROLLBACK TO task_closure", []).map_err(db)?; }
        tx.execute("RELEASE task_closure", []).map_err(db)?;
        if conflict {
            rejected_ids.insert(task_id.clone());
            for row in group {
                rejected.insert((row.table.as_str(), row.key.as_str()));
                rejected_ids.insert(row.key.clone());
                let detail = format!("task {task_id} input/execution/delivery closure conflicts or lacks its incoming parent; the complete local unit is kept");
                record_conflict(tx, peer_id, &row.table, &row.key, &detail)?;
                outcome.conflicts.push(CognitionConflict { table: row.table.clone(), key: row.key.clone(), detail });
            }
        } else {
            outcome.inserted += part.inserted;
            outcome.updated += part.updated;
            outcome.unchanged += part.unchanged;
        }
    }
    Ok((outcome, owned, rejected, rejected_ids))
}

/// Every string value and every object key, recursively: window call_states
/// hold task ids as MAP KEYS, and sealed S0 refs can appear nested anywhere.
fn json_holds_any_id(value: &serde_json::Value, ids: &HashSet<String>) -> bool {
    match value {
        serde_json::Value::Object(map) => map.iter().any(|(key, v)| {
            ids.contains(key.as_str()) || json_holds_any_id(v, ids)
        }),
        serde_json::Value::Array(items) => items.iter().any(|v| json_holds_any_id(v, ids)),
        serde_json::Value::String(text) => ids.contains(text),
        _ => false,
    }
}

/// What an imported delta inherits from its stored source chain that the
/// import must refuse.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum InheritedConflict {
    /// A stored window in the chain names a task the closure rejected.
    RejectedTask(String),
    /// The manifest sent this chain window, but the store kept a different
    /// local body under its id, so the delta would fold over the receiver's
    /// call states instead of the publisher's.
    ShadowedSource(String),
}

/// Walk an imported delta's source chain through the windows actually stored,
/// back to the nearest complete body. The baseline it inherits is the stored
/// one, never a manifest candidate that lost reconciliation. A body that is
/// not JSON cannot be shown safe and is an error. `clean` holds windows
/// already walked without a conflict in this import, so deltas sharing a
/// chain read each stored body once.
pub(super) fn stored_chain_conflict(
    conn: &rusqlite::Connection,
    source: &str,
    imported: &HashMap<&str, &str>,
    rejected_ids: &HashSet<String>,
    clean: &mut HashSet<String>,
) -> Result<Option<InheritedConflict>> {
    let mut seen = Vec::new();
    let mut next = Some(source.to_owned());
    while let Some(id) = next.take() {
        if clean.contains(&id) || seen.contains(&id) {
            break;
        }
        seen.push(id.clone());
        let stored: Option<String> = conn.query_row(
            "SELECT body FROM context_windows WHERE window_id=?1", [id.as_str()], |r| r.get(0),
        ).optional().map_err(db)?;
        let Some(stored) = stored else { break };
        let body: serde_json::Value = serde_json::from_str(&stored)
            .with_context(|| format!("stored context window {id} body is not JSON"))?;
        if body.get("call_states").is_some_and(|states| json_holds_any_id(states, rejected_ids)) {
            return Ok(Some(InheritedConflict::RejectedTask(id)));
        }
        if imported.get(id.as_str()).is_some_and(|sent| *sent != stored) {
            return Ok(Some(InheritedConflict::ShadowedSource(id)));
        }
        if body.get("call_states_delta").and_then(serde_json::Value::as_bool) == Some(true) {
            next = body.pointer("/base/source_window").and_then(serde_json::Value::as_str).map(str::to_owned);
        }
    }
    clean.extend(seen);
    Ok(None)
}

/// A rejected task delivery must not survive through consumers committed in
/// an earlier table phase. Rather than mutating sealed step/window records
/// (which would falsify their identity), the ENTIRE import transaction is
/// rejected when a dependency cannot be established as safe: the peer gets an
/// honest "publication refused", never a half-applied snapshot or fake ACK.
pub(super) fn verify_no_rejected_task_consumers(
    store: &Store,
    tx: &Transaction<'_>,
    rows: &[&CognitionRow],
    derivatives: &[CognitionDerivative],
    rejected: &HashSet<(&str, &str)>,
    rejected_ids: &HashSet<String>,
) -> Result<()> {
    if rejected.is_empty() {
        return Ok(());
    }
    let refuse = |what: String| -> Result<()> {
        bail!("cognition import refused: task closure rejection cannot publish dependent {what}; the complete import is rolled back, nothing was applied")
    };

    // The seq of every rejected staged raw event, for from/to range tests.
    let rejected_raw_seqs: Vec<(String, i64)> = {
        let mut out = Vec::new();
        for (_table, key) in rejected.iter().filter(|(table, _)| *table == "session_events") {
            let row: Option<(String, i64)> = rows.iter().copied()
                .find(|r| r.table == "session_events" && r.key == *key)
                .and_then(|r| {
                    Some((r.value("session_id")?.to_owned(), r.value("seq")?.parse::<i64>().ok()?))
                });
            if let Some(pair) = row { out.push(pair); }
        }
        out
    };

    // Union of session_ids so a range can only match its own branch.
    let rejected_sessions: HashSet<&str> =
        rejected_raw_seqs.iter().map(|(session, _)| session.as_str()).collect();

    // Window bodies by window_id (manifest + existing chain head reads).
    let window_body = |id: &str| -> Result<Option<serde_json::Value>> {
        if let Some(body) = rows.iter().copied()
            .find(|r| r.table == "context_windows" && r.key == id)
            .and_then(|r| r.value("body"))
        {
            return Ok(serde_json::from_str(body).ok());
        }
        let body: Option<String> = tx.query_row(
            "SELECT body FROM context_windows WHERE window_id=?1", [id], |r| r.get(0),
        ).optional().map_err(db)?;
        Ok(body.and_then(|body| serde_json::from_str(&body).ok()))
    };

    let is_delta = |body: &serde_json::Value| {
        body.get("call_states_delta").and_then(serde_json::Value::as_bool) == Some(true)
    };

    // Transitive dirty-window closure: direct id hits, from/to ranges that
    // cover a rejected raw seq, and base.source_window predecessors.
    let mut dirty_windows: HashSet<String> = HashSet::new();
    let mut work: Vec<String> = rows.iter().copied()
        .filter(|r| r.table == "context_windows")
        .map(|r| r.key.clone())
        .collect();
    // Seed with windows any rejected step's frozen context points at.
    for row in rows.iter().copied().filter(|r| r.table == "subject_steps") {
        if let Some(data) = row.value("data").and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok()) {
            if let Some(id) = data.get("input_plan_ref")
                .and_then(|o| o.get("digest")).and_then(serde_json::Value::as_str)
                .and_then(|d| store.cas.read_object(&Digest(d.to_owned())).ok())
                .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                .and_then(|plan| plan.pointer("/context/source/window_id").and_then(serde_json::Value::as_str).map(str::to_owned))
            {
                if json_holds_any_id(&data, rejected_ids) { dirty_windows.insert(id); }
            }
        }
    }
    while let Some(id) = work.pop() {
        let Some(body) = window_body(&id)? else { continue };
        if dirty_windows.contains(&id) {
            // Propagate to predecessor and to windows naming this as source.
            if let Some(pred) = body.pointer("/base/source_window").and_then(serde_json::Value::as_str) {
                if dirty_windows.insert(pred.to_owned()) { work.push(pred.to_owned()); }
            }
            continue;
        }
        let hit_ids = json_holds_any_id(&body, rejected_ids);
        let hit_range = rejected_sessions.contains(
            body.get("scope_id").or_else(|| body.pointer("/base/scope_id")).and_then(serde_json::Value::as_str).unwrap_or(""),
        ) && {
            let from = body.pointer("/base/from").or_else(|| body.get("from")).and_then(serde_json::Value::as_i64);
            let to = body.pointer("/base/to").or_else(|| body.get("to")).and_then(serde_json::Value::as_i64);
            matches!((from, to), (Some(f), Some(t))
                if rejected_raw_seqs.iter().any(|(s, seq)| *seq >= f && *seq <= t
                    && (body.get("scope_id").or_else(|| body.pointer("/base/scope_id"))
                        .and_then(serde_json::Value::as_str) == Some(s.as_str()))))
        };
        // A delta body's call states only mean something over its source's
        // effective baseline, so a delta successor of a dirty window is dirty.
        // Which source body a delta actually inherits from is known only once
        // rows are reconciled; the import checks that stored chain then.
        let hit_source = is_delta(&body)
            && body.pointer("/base/source_window").and_then(serde_json::Value::as_str)
                .is_some_and(|source| dirty_windows.contains(source));
        if hit_ids || hit_range || hit_source {
            dirty_windows.insert(id.clone());
            if let Some(pred) = body.pointer("/base/source_window").and_then(serde_json::Value::as_str) {
                work.push(pred.to_owned());
            }
            // Successor windows in the same manifest that name this window
            // as their source inherit the contamination.
            for candidate in rows.iter().copied().filter(|r| r.table == "context_windows") {
                if !dirty_windows.contains(candidate.key.as_str()) { work.push(candidate.key.clone()); }
            }
        }
    }
    // Steps whose frozen S0 selects rejected deliveries or a dirty window.
    for row in rows.iter().copied().filter(|r| r.table == "subject_steps") {
        let Some(data) = row.value("data").and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok()) else { continue };
        let plan: Option<serde_json::Value> = data.get("input_plan_ref")
            .and_then(|o| o.get("digest")).and_then(serde_json::Value::as_str)
            .and_then(|d| store.cas.read_object(&Digest(d.to_owned())).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let Some(plan) = plan else {
            // Cannot verify this step's dependency closure while its own
            // data mentions rejected facts: refuse rather than guess.
            if json_holds_any_id(&data, rejected_ids) {
                return refuse(format!("subject step {} with unresolved input plan", row.key));
            }
            continue;
        };
        let window = plan.pointer("/context/source/window_id").and_then(serde_json::Value::as_str);
        if json_holds_any_id(&plan, rejected_ids)
            || window.is_some_and(|id| dirty_windows.contains(id) || rejected_ids.contains(id))
        {
            return refuse(format!("subject step {} frozen input", row.key));
        }
    }
    // Dirty imported windows or any derivative of one fail publication.
    if !dirty_windows.is_empty() {
        let mut dirty: Vec<_> = dirty_windows.iter().cloned().collect();
        dirty.sort();
        return refuse(format!("context window generations {dirty:?}"));
    }
    for derivative in derivatives {
        if dirty_windows.contains(derivative.window_id.to_string().as_str()) {
            return refuse(format!("derivative {}:{}", derivative.window_id, derivative.idx));
        }
    }
    // An imported context_window_scopes row naming a rejected window's scope
    // is safe only when no window became dirty — already covered above.
    Ok(())
}

#[cfg(test)]
mod delta_window_tests {
    use super::*;

    fn window(id: &str, generation: u32, body: serde_json::Value) -> CognitionRow {
        CognitionRow {
            table: "context_windows".into(),
            key: id.into(),
            values: vec![
                ("window_id".into(), Some(id.into())),
                ("scope_id".into(), Some("scope".into())),
                ("generation".into(), Some(generation.to_string())),
                ("body".into(), Some(body.to_string())),
                ("commit_seq".into(), Some("1".into())),
            ],
        }
    }

    /// A delta body depends on its source's baseline: a delta successor of a
    /// window that names a rejected task is dirty too, and once rows are
    /// reconciled an import cannot publish a delta (however its marker is
    /// spelled) that does not sit on its named source, or whose stored source
    /// chain holds a rejected task even when the manifest sent a clean
    /// same-id source that lost to the local body, or whose chain kept a local
    /// body in place of one the manifest sent.
    #[test]
    fn delta_windows_follow_their_source_through_closure_and_import() {
        let dir = std::env::temp_dir().join(format!("shenko-delta-closure-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        let delta = |id: &str, source: &str| serde_json::json!({
            "id": id, "base": {"source_window": source}, "call_states": {}, "call_states_delta": true,
        });
        let rows = [
            window("w1", 1, serde_json::json!({"id": "w1", "base": null,
                "call_states": {"rejected-task": [[0, "Unknown"]]}})),
            window("w2", 2, delta("w2", "w1")),
            window("w3", 3, delta("w3", "w2")),
            window("w4", 4, serde_json::json!({"id": "w4", "base": {"source_window": "w3"}, "call_states": {}})),
        ];
        let rejected = HashSet::from([("tasks", "rejected-task")]);
        let rejected_ids = HashSet::from(["rejected-task".to_owned()]);
        {
            let mut conn = store.ledger.conn.lock();
            let tx = conn.transaction().unwrap();
            let refs: Vec<&CognitionRow> = rows.iter().collect();
            let error = verify_no_rejected_task_consumers(&store, &tx, &refs, &[], &rejected, &rejected_ids)
                .unwrap_err().to_string();
            assert!(error.contains(r#"["w1", "w2", "w3"]"#), "{error}");

            // A stored chain is walked through its deltas back to the
            // complete body that holds the id.
            for (id, generation, body) in [
                ("held", 10, serde_json::json!({"id": "held", "call_states": {"rejected-task": [[0, "Unknown"]]}})),
                ("held-delta", 11, delta("held-delta", "held")),
                ("clean", 20, serde_json::json!({"id": "clean", "call_states": {"other": [[0, "Unknown"]]}})),
            ] {
                tx.execute("INSERT INTO context_windows(window_id,scope_id,generation,body,commit_seq) VALUES(?1,'scope',?2,?3,1)",
                    rusqlite::params![id, generation, body.to_string()]).unwrap();
            }
            let none = HashMap::new();
            assert_eq!(stored_chain_conflict(&tx, "held-delta", &none, &rejected_ids, &mut HashSet::new()).unwrap(),
                Some(InheritedConflict::RejectedTask("held".into())));
            assert_eq!(stored_chain_conflict(&tx, "clean", &none, &rejected_ids, &mut HashSet::new()).unwrap(), None);
        }

        // A peer's source P5 loses to the local L5 at the same generation, so
        // its delta P6 would land over L5: the import is refused and nothing
        // of it is published. A receiver without L5 takes both.
        let insert = |store: &Store, id: &str, generation: i64, body: serde_json::Value| {
            store.ledger.conn.lock().execute(
                "INSERT INTO context_windows(window_id,scope_id,generation,body,commit_seq) VALUES(?1,'branch',?2,?3,1)",
                rusqlite::params![id, generation, body.to_string()]).unwrap();
        };
        let peer = Store::open(dir.join("peer.db"), dir.join("peer-cas")).unwrap();
        insert(&peer, "p5", 5, serde_json::json!({"id": "p5", "call_states": {"call": [[1, "Unknown"]]}}));
        // The delta marker written with a JSON escape is still the marker.
        let escaped = delta("p6", "p5").to_string().replace("\"call_states_delta\"", "\"call_states\\u005fdelta\"");
        assert!(!escaped.contains("call_states_delta"));
        peer.ledger.conn.lock().execute(
            "INSERT INTO context_windows(window_id,scope_id,generation,body,commit_seq) VALUES('p6','branch',6,?1,1)",
            [escaped]).unwrap();
        let export = peer.export_cognition(&Default::default()).unwrap();
        let mut archive = Vec::new();
        export.write_archive(&mut archive).unwrap();
        drop(export);
        let local = Store::open(dir.join("local.db"), dir.join("local-cas")).unwrap();
        insert(&local, "l5", 5, serde_json::json!({"id": "l5", "call_states": {}}));
        let error = local.import_cognition_archive(&archive[..], &Default::default()).unwrap_err().to_string();
        assert!(error.contains("folds its call states over p5, but generation 5 of its scope is l5"), "{error}");
        let published: i64 = local.ledger.conn.lock().query_row(
            "SELECT COUNT(*) FROM context_windows WHERE window_id IN ('p5','p6')", [], |row| row.get(0)).unwrap();
        assert_eq!(published, 0);
        let fresh = Store::open(dir.join("fresh.db"), dir.join("fresh-cas")).unwrap();
        fresh.import_cognition_archive(&archive[..], &Default::default()).unwrap();
        let published: i64 = fresh.ledger.conn.lock().query_row(
            "SELECT COUNT(*) FROM context_windows WHERE window_id IN ('p5','p6')", [], |row| row.get(0)).unwrap();
        assert_eq!(published, 2);

        // The peer's s holds no rejected id, but the receiver keeps its own
        // conflicting s, which does: the delta d would inherit the task the
        // closure rejects (an orphan operation), so nothing is published.
        let peer = Store::open(dir.join("peer2.db"), dir.join("peer2-cas")).unwrap();
        insert(&peer, "s", 5, serde_json::json!({"id": "s", "call_states": {"call": [[1, "Unknown"]]}}));
        insert(&peer, "d", 6, delta("d", "s"));
        peer.ledger.conn.lock().execute("INSERT INTO operations(operation_id,data,updated_commit_seq) \
            VALUES('op','{\"task_id\":\"rejected-task\"}',1)", []).unwrap();
        let export = peer.export_cognition(&Default::default()).unwrap();
        let mut archive = Vec::new();
        export.write_archive(&mut archive).unwrap();
        drop(export);
        let local = Store::open(dir.join("local2.db"), dir.join("local2-cas")).unwrap();
        insert(&local, "s", 5, serde_json::json!({"id": "s", "call_states": {"rejected-task": [[1, "Unknown"]]}}));
        let error = local.import_cognition_archive(&archive[..], &Default::default()).unwrap_err().to_string();
        assert!(error.contains("context window d, which inherits a rejected task from stored window s"), "{error}");
        let published: i64 = local.ledger.conn.lock().query_row(
            "SELECT COUNT(*) FROM context_windows WHERE window_id='d'", [], |row| row.get(0)).unwrap();
        assert_eq!(published, 0);

        // With no rejected task, a same-id source the receiver keeps with
        // different call states still changes the baseline d was computed
        // over, so d is refused rather than folded over the wrong states.
        let peer = Store::open(dir.join("peer3.db"), dir.join("peer3-cas")).unwrap();
        insert(&peer, "s", 5, serde_json::json!({"id": "s", "call_states": {"call": [[1, "Succeeded"]]}}));
        insert(&peer, "d", 6, delta("d", "s"));
        let export = peer.export_cognition(&Default::default()).unwrap();
        let mut archive = Vec::new();
        export.write_archive(&mut archive).unwrap();
        drop(export);
        let local = Store::open(dir.join("local3.db"), dir.join("local3-cas")).unwrap();
        insert(&local, "s", 5, serde_json::json!({"id": "s", "call_states": {"call": [[1, "Failed"]]}}));
        let error = local.import_cognition_archive(&archive[..], &Default::default()).unwrap_err().to_string();
        assert!(error.contains("context window d folds its call states over window s, whose imported body lost"),
            "{error}");
        let published: i64 = local.ledger.conn.lock().query_row(
            "SELECT COUNT(*) FROM context_windows WHERE window_id='d'", [], |row| row.get(0)).unwrap();
        assert_eq!(published, 0);
        drop((store, peer, local, fresh));
        let _ = std::fs::remove_dir_all(dir);
    }
}
