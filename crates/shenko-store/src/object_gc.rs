//! Bounded reclamation of superseded subject input plans.
//!
//! Input plans are immutable evidence while a step is live.  Once a terminal
//! step is outside the configured recovery window, this module records a
//! durable retirement fact and may release only that plan's root object.  The
//! original step row remains readable in the ledger; `cognition::closure`
//! excludes the retired input field when computing new roots.  Child objects
//! are deliberately left alone: retaining an unreachable child is safe, while
//! deleting one without a complete graph mark pass could break another root.

use std::collections::{BTreeMap, HashMap, HashSet};

use anyhow::{Result, ensure};
use rusqlite::{Connection, params, types::ValueRef};
use serde::Serialize;

use shenko_types::object::Digest;
use shenko_types::subject::SubjectStep;

use crate::cas::DigestSearch;
use crate::roots::CasWriteFence;
use crate::store::Store;

/// Finite limits for one maintenance pass.  A pass can be repeated until its
/// report has no candidates; no pass materializes the CAS closure.
#[derive(Debug, Clone, Serialize)]
pub struct ObjectGcPolicy {
    /// Keep this many newest steps on each branch fully recoverable.
    pub retain_recent_steps: u64,
    /// Maximum retirement candidates examined in one pass.
    pub max_objects: usize,
    /// Maximum bytes unlinked in one pass.
    pub max_bytes: u64,
    /// Maximum time to wait for active CAS writers.
    pub fence_wait_ms: u64,
}

impl Default for ObjectGcPolicy {
    fn default() -> Self {
        Self {
            retain_recent_steps: 64,
            max_objects: 256,
            max_bytes: 512 * 1024 * 1024,
            fence_wait_ms: 2_000,
        }
    }
}

impl ObjectGcPolicy {
    fn validate(&self) -> Result<()> {
        ensure!(self.retain_recent_steps > 0, "object GC must retain a positive recovery window");
        ensure!(self.max_objects > 0 && self.max_objects <= 10_000,
            "object GC object budget is outside its finite bound");
        ensure!(self.max_bytes > 0 && self.max_bytes <= 8 * 1024 * 1024 * 1024,
            "object GC byte budget is outside its finite bound");
        ensure!(self.fence_wait_ms <= 60_000, "object GC fence wait is outside its finite bound");
        Ok(())
    }
}

/// One bounded reclamation result. `retired` counts durable lifecycle rows
/// newly written; `released` counts CAS roots actually unlinked.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ObjectGcReport {
    pub candidates: usize,
    pub retired: usize,
    pub released: usize,
    pub released_bytes: u64,
    pub retained_references: usize,
    pub missing_objects: usize,
}

#[derive(Debug)]
struct InputCandidate {
    step_id: String,
    branch_id: String,
    digest: Digest,
}

impl Store {
    /// Retire old terminal input plans and release their root objects in one
    /// bounded pass.  This is an explicit maintenance operation: callers can
    /// schedule it after a subject step or expose it through an operator CLI.
    /// The CAS fence spans root discovery and unlink, so a concurrent writer
    /// cannot publish a reference to an object being reclaimed.
    pub fn reclaim_retired_objects(&self, policy: &ObjectGcPolicy) -> Result<ObjectGcReport> {
        policy.validate()?;
        let _fence = CasWriteFence::acquire(self.cas.base(), policy.fence_wait_ms)?;
        let mut report = ObjectGcReport::default();

        let candidates = {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction()?;
            let mut branches = BTreeMap::<String, u64>::new();
            {
                let mut statement = tx.prepare(
                    "SELECT branch_id,MAX(step_no) FROM subject_steps GROUP BY branch_id",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? as u64))
                })?;
                for row in rows { let (branch, max) = row?; branches.insert(branch, max); }
            }
            let mut candidates = Vec::new();
            {
                let mut statement = tx.prepare(
                    "SELECT step_id,branch_id,step_no,state,data
                       FROM subject_steps
                      WHERE state IN ('committed','retired')
                      ORDER BY CASE WHEN EXISTS(
                          SELECT 1 FROM subject_input_retirements r
                           WHERE r.step_id=subject_steps.step_id
                      ) THEN 1 ELSE 0 END,
                      branch_id,step_no",
                )?;
                let rows = statement.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)? as u64,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ))
                })?;
                for row in rows {
                    let (step_id, branch_id, step_no, _state, data) = row?;
                    let Some(max_step) = branches.get(&branch_id).copied() else { continue; };
                    if step_no.saturating_add(policy.retain_recent_steps) > max_step { continue; }
                    let step: SubjectStep = match serde_json::from_str(&data) {
                        Ok(step) => step,
                        Err(_) => continue,
                    };
                    let Some(input) = step.input_plan_ref else { continue; };
                    candidates.push(InputCandidate { step_id, branch_id, digest: input.digest });
                    if candidates.len() >= policy.max_objects { break; }
                }
            }
            let mut inserted = 0usize;
            if !candidates.is_empty() {
                let seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq),0)+1 FROM commit_log", [], |row| row.get(0),
                )?;
                for candidate in &candidates {
                    inserted += tx.execute(
                        "INSERT OR IGNORE INTO subject_input_retirements
                            (step_id,branch_id,digest,retired_at_seq,reason)
                         VALUES (?1,?2,?3,?4,?5)",
                        params![candidate.step_id, candidate.branch_id, candidate.digest.0,
                            seq, "terminal input plan outside recovery window"],
                    )?;
                }
                if inserted > 0 {
                    let ledger_id: String = tx.query_row(
                        "SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |row| row.get(0),
                    )?;
                    let incarnation = self.capabilities.incarnation.to_string();
                    tx.execute(
                        "INSERT INTO commit_log (ledger_id,seq,incarnation,entity_count)
                         VALUES (?1,?2,?3,?4)",
                        params![ledger_id, seq, incarnation, inserted as i64],
                    )?;
                }
                report.retired = inserted;
            }
            tx.commit()?;
            candidates
        };
        report.candidates = candidates.len();

        // A retirement row is only a candidate. Keep the object if any other
        // durable carrier still contains its digest. This is a conservative
        // byte search: false positives retain data; false negatives cannot
        // arise from an omitted known carrier.
        let referenced = {
            let conn = self.ledger.conn.lock();
            directly_referenced(&conn, &candidates)?
        };
        let pending: Vec<&InputCandidate> = candidates.iter()
            .filter(|candidate| !referenced.contains(&candidate.step_id)).collect();
        report.retained_references = candidates.len() - pending.len();
        // A durable decision/receipt can point to the candidate through one
        // or more CAS objects, so SQL text alone is insufficient. Read every
        // object once with a fixed buffer and preserve any candidate it names.
        // This never builds the closure or reads all objects into memory.
        let mut cas_referenced = HashSet::<Digest>::new();
        let own: HashSet<&Digest> = pending.iter().map(|candidate| &candidate.digest).collect();
        if !own.is_empty() {
            let wanted = DigestSearch::new(own.iter().copied());
            for object in self.cas.object_digests()? {
                if own.contains(&object) { continue; }
                self.cas.digest_matches(&object, &wanted, &mut cas_referenced)?;
            }
        }
        let pinned = crate::roots::pinned_objects(&self.cas)?;
        if !pinned.missing.is_empty() {
            report.retained_references += pending.len();
            return Ok(report);
        }
        // Only `pending`: a plan a SQL row still names was counted as retained
        // above and must survive, or that row's readers fail on every start.
        for candidate in pending {
            if report.released >= policy.max_objects { break; }
            if cas_referenced.contains(&candidate.digest) {
                report.retained_references += 1;
                continue;
            }
            if pinned.digests.contains(&candidate.digest) {
                report.retained_references += 1;
                continue;
            }
            let Some(bytes) = self.cas.object_size(&candidate.digest) else {
                report.missing_objects += 1;
                continue;
            };
            if report.released_bytes.saturating_add(bytes) > policy.max_bytes { break; }
            if self.cas.remove_object(&candidate.digest)? {
                report.released += 1;
                report.released_bytes += bytes;
            }
        }
        Ok(report)
    }
}

const STEP_TABLES: [&str; 2] = ["subject_steps", "subject_request_attempts"];

fn quoted(identifier: &str) -> String { format!("\"{}\"", identifier.replace('"', "\"\"")) }

/// The step ids of the candidates whose plan some ledger row still names,
/// apart from the retired field itself. Every table is read once, whatever
/// the number of candidates.
fn directly_referenced(conn: &Connection, candidates: &[InputCandidate]) -> Result<HashSet<String>> {
    let mut referenced = HashSet::new();
    if candidates.is_empty() { return Ok(referenced); }
    let mut steps_by_digest = HashMap::<&Digest, Vec<&str>>::new();
    for candidate in candidates {
        steps_by_digest.entry(&candidate.digest).or_default().push(&candidate.step_id);
    }
    let wanted = DigestSearch::new(steps_by_digest.keys().copied());
    let candidate_plans: HashMap<&str, &Digest> = candidates.iter()
        .map(|candidate| (candidate.step_id.as_str(), &candidate.digest)).collect();
    let mut found = HashSet::new();
    let mut tables = conn.prepare(
        "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name",
    )?;
    let names = tables.query_map([], |row| row.get::<_, String>(0))?;
    for table in names {
        let table = table?;
        if table == "subject_input_retirements" { continue; }
        let mut statement = conn.prepare(&format!("SELECT * FROM {}", quoted(&table)))?;
        let columns = statement.column_count();
        let step_column = if STEP_TABLES.contains(&table.as_str()) { Some(statement.column_index("step_id")?) } else { None };
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            found.clear();
            if table == "stream_packs" {
                for text in crate::stream_packs::texts(&row.get::<_, Vec<u8>>("data")?)? { wanted.find(text.as_bytes(), &mut found); }
            }
            for column in 0..columns {
                if let ValueRef::Text(bytes) | ValueRef::Blob(bytes) = row.get_ref(column)? {
                    wanted.find(bytes, &mut found);
                }
            }
            if found.is_empty() { continue; }
            let own: Option<String> = step_column.map(|column| row.get(column)).transpose()?;
            for step in found.iter().flat_map(|digest| &steps_by_digest[digest]) {
                if own.as_deref() != Some(*step) { referenced.insert((*step).to_owned()); }
            }
            // A step's own rows name its plan by definition; there only the
            // other fields of its record count.
            if let Some(own) = own && let Some(plan) = candidate_plans.get(own.as_str()) && found.contains(*plan) {
                let mut value: serde_json::Value = serde_json::from_str(&row.get::<_, String>("data")?).unwrap_or_default();
                if let Some(object) = value.as_object_mut() { object.remove("input_plan_ref"); }
                found.clear();
                wanted.find(&serde_json::to_vec(&value)?, &mut found);
                if found.contains(*plan) { referenced.insert(own); }
            }
        }
    }
    Ok(referenced)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_is_finite_and_keeps_a_recovery_window() {
        let policy = ObjectGcPolicy::default();
        assert!(policy.validate().is_ok());
        assert_eq!(policy.retain_recent_steps, 64);
        assert_eq!(policy.max_objects, 256);
        assert_eq!(policy.max_bytes, 512 * 1024 * 1024);
    }

    #[test]
    fn retired_input_is_not_a_live_direct_reference_but_another_step_is() -> Result<()> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE subject_steps(step_id TEXT, data TEXT);
             CREATE TABLE subject_request_attempts(step_id TEXT, data TEXT);
             CREATE TABLE subject_input_retirements(step_id TEXT, digest TEXT);",
        )?;
        let digest = Digest::blake3(b"retired-plan");
        let data = serde_json::json!({
            "input_plan_ref": {"digest": digest.0},
            "model_result_ref": null,
        });
        conn.execute(
            "INSERT INTO subject_steps(step_id,data) VALUES(?1,?2)",
            params!["retired", serde_json::to_string(&data)?],
        )?;
        let candidate = InputCandidate {
            step_id: "retired".into(),
            branch_id: "branch".into(),
            digest: digest.clone(),
        };
        let candidates = [candidate];
        assert!(directly_referenced(&conn, &candidates)?.is_empty());
        conn.execute(
            "INSERT INTO subject_steps(step_id,data) VALUES(?1,?2)",
            params!["live", serde_json::to_string(&serde_json::json!({"ref": digest}))?],
        )?;
        assert_eq!(directly_referenced(&conn, &candidates)?, HashSet::from(["retired".to_owned()]));
        Ok(())
    }

    /// The work is one pass over the rows, whatever the number of candidates.
    #[test]
    fn many_candidates_read_every_table_once() -> Result<()> {
        use std::sync::{Arc, atomic::{AtomicUsize, Ordering}};
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE subject_steps(step_id TEXT, data TEXT);
             CREATE TABLE subject_request_attempts(step_id TEXT, data TEXT);",
        )?;
        let candidates: Vec<InputCandidate> = (0..64).map(|n| InputCandidate {
            step_id: format!("step-{n}"), branch_id: "branch".into(),
            digest: Digest::blake3(format!("plan {n}").as_bytes()),
        }).collect();
        for candidate in &candidates {
            let own = serde_json::json!({"input_plan_ref": {"digest": candidate.digest.0}}).to_string();
            conn.execute("INSERT INTO subject_steps VALUES(?1,?2)", params![candidate.step_id, own])?;
            for _ in 0..20 {
                conn.execute("INSERT INTO subject_request_attempts VALUES(?1,?2)", params![candidate.step_id, own])?;
            }
        }
        // One step's own attempt also names its plan outside the retired field.
        conn.execute("INSERT INTO subject_request_attempts VALUES('step-7',?1)",
            [serde_json::json!({"input_plan_ref": null, "receipt": candidates[7].digest.0}).to_string()])?;
        // Every SQLite instruction counts, so any further read would show.
        let steps = Arc::new(AtomicUsize::new(0));
        let counter = steps.clone();
        conn.progress_handler(1, Some(move || { counter.fetch_add(1, Ordering::Relaxed); false }));
        assert!(directly_referenced(&conn, &candidates[..1])?.is_empty());
        let one = steps.swap(0, Ordering::Relaxed);
        assert_eq!(directly_referenced(&conn, &candidates)?, HashSet::from(["step-7".to_owned()]));
        assert_eq!(steps.load(Ordering::Relaxed), one, "64 candidates read more than one candidate");
        Ok(())
    }

    /// A plan another row still names stays on disk even though no CAS object
    /// names it; an unnamed old plan is released.
    #[test]
    fn a_plan_named_by_a_ledger_row_survives_the_pass_that_retires_it() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("gc.db"), dir.path().join("cas"))?;
        let branch = shenko_types::ids::BranchId::new();
        let mut plans = Vec::new();
        for step_no in 1..=3u64 {
            let plan = store.cas.seal_object(format!("plan {step_no}").as_bytes(), "application/json", "gc", "plan", 1)?.object;
            let step = SubjectStep {
                step_id: shenko_types::ids::EntityId::new(), branch_id: branch.clone(), step_no,
                expected_parent_commit: shenko_types::commit::CommitRef::new(
                    store.ledger.ledger_id(), shenko_types::ids::LedgerSeq(0)),
                controller_epoch: shenko_types::ids::ControllerEpoch(1),
                software_generation: Default::default(),
                state: shenko_types::subject::SubjectStepState::Committed,
                input_plan_ref: Some(plan.clone()), context_revision: None, active_request_id: None,
                active_attempt_id: None, model_result_ref: None, model_outcome_ref: None, decision_ref: None,
                commit_ref: None, retry_reason_ref: None,
                record_revision: shenko_types::ids::RecordRevision(0), created_by_step_id: None,
            };
            store.ledger.conn.lock().execute(
                "INSERT INTO subject_steps(step_id,branch_id,step_no,state,data,updated_commit_seq)
                 VALUES(?1,?2,?3,'committed',?4,1)",
                params![step.step_id.to_string(), branch.0.to_string(), step_no as i64, serde_json::to_string(&step)?],
            )?;
            plans.push(plan);
        }
        store.ledger.conn.lock().execute(
            "INSERT INTO memory_entries(entry_id,agent_id,kind,content) VALUES('carrier','a','note',?1)",
            [serde_json::to_string(&serde_json::json!({"context_ref": plans[0]}))?],
        )?;

        let report = store.reclaim_retired_objects(&ObjectGcPolicy { retain_recent_steps: 1, ..Default::default() })?;

        assert_eq!((report.candidates, report.retained_references, report.released), (2, 1, 1), "{report:?}");
        assert!(store.cas.object_exists(&plans[0].digest), "a referenced plan was deleted");
        assert!(!store.cas.object_exists(&plans[1].digest));
        assert!(store.cas.object_exists(&plans[2].digest));
        Ok(())
    }
}
