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

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, params, types::ValueRef};
use serde::Serialize;

use shenko_types::object::{Digest, ObjectRef};
use shenko_types::subject::{StepDecision, SubjectStep, SubjectStepState};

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
    decision: Option<ObjectRef>,
}

impl Store {
    /// Run at most once per clean shutdown, after subject and heartbeat teardown.
    /// The watermark counts unretired old terminal steps on one branch. Zero disables GC.
    pub fn maintain_retired_objects(&self, watermark: u64) -> Result<Option<ObjectGcReport>> {
        if watermark == 0 { return Ok(None); }
        let policy = ObjectGcPolicy { max_objects: 64, fence_wait_ms: 0, ..Default::default() };
        let Some(conn) = self.ledger.conn.try_lock() else { return Ok(None); };
        let due: bool = conn.query_row(
            "WITH heads AS (SELECT branch_id, MAX(step_no) AS tip FROM subject_steps GROUP BY branch_id)
             SELECT EXISTS(SELECT 1 FROM subject_steps s JOIN heads USING(branch_id)
               WHERE s.state IN ('committed','retired') AND s.step_no <= tip - ?1
                 AND json_extract(s.data,'$.input_plan_ref.digest') IS NOT NULL
                 AND NOT EXISTS (SELECT 1 FROM subject_input_retirements r WHERE r.step_id=s.step_id)
               GROUP BY branch_id HAVING COUNT(*) >= ?2)",
            params![policy.retain_recent_steps, watermark], |row| row.get(0))?;
        drop(conn);
        if !due { return Ok(None); }
        self.reclaim_retired_objects(&policy).map(Some)
    }

    /// A missing seal is historical only with a matching durable retirement.
    pub fn input_plan_pruned(&self, step: &SubjectStep) -> Result<bool, shenko_types::error::ShenkoError> {
        self.retired_seal_matches(step, step.input_plan_ref.as_ref())
    }

    pub(crate) fn retired_seal_matches(&self, step: &SubjectStep, seal: Option<&ObjectRef>) -> Result<bool, shenko_types::error::ShenkoError> {
        if !matches!(step.state, SubjectStepState::Committed | SubjectStepState::Retired) { return Ok(false); }
        self.ledger.conn.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM subject_input_retirements r JOIN subject_steps s USING(step_id,branch_id)
              WHERE r.step_id=?1 AND r.branch_id=?2 AND s.state IN ('committed','retired')
                AND r.digest=json_extract(s.data,'$.input_plan_ref.digest') AND (?3 IS NULL OR r.digest=?3))",
            params![step.step_id.to_string(), step.branch_id.0.to_string(), seal.map(|p| &p.digest.0)],
            |row| row.get(0)).map_err(crate::store::storage_error)
    }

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
                        AND step_id NOT IN (SELECT step_id FROM subject_request_attempts
                          WHERE state NOT IN ('terminal',json_quote('terminal')) OR json_extract(data,'$.state') IS NOT 'terminal'
                             OR COALESCE(json_extract(data,'$.resolved_terminal.outcome.termination.kind'),
                                         json_extract(data,'$.terminal.outcome.termination.kind'),'unknown') NOT IN ('provider_terminal','never_dispatched','transport_rejected'))
                        AND step_id NOT IN (SELECT json_extract(data,'$.created_by_step_id') FROM tasks
                          WHERE json_extract(data,'$.created_by_step_id') IS NOT NULL
                            AND json_extract(data,'$.state.status') IS NOT 'terminal')
                        AND step_id NOT IN (SELECT step_id FROM subject_intents WHERE state != 'settled'
                          OR intent_id IN (SELECT operation_id FROM reconciliation_cases WHERE state != 'resolved'))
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
                    if step.step_id.to_string() != step_id || step.branch_id.0.to_string() != branch_id
                        || step.step_no != step_no || !matches!(step.state, SubjectStepState::Committed | SubjectStepState::Retired) { continue; }
                    let Some(input) = step.input_plan_ref else { continue; };
                    if !self.cas.object_exists(&input.digest) { continue; }
                    candidates.push(InputCandidate { step_id, branch_id, digest: input.digest, decision: step.decision_ref });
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
                    ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM subject_input_retirements
                        WHERE step_id=?1 AND branch_id=?2 AND digest=?3)",
                        params![candidate.step_id, candidate.branch_id, candidate.digest.0], |r| r.get::<_, bool>(0))?,
                        "conflicting input retirement");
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
            let decisions: HashMap<_, _> = pending.iter().filter_map(|candidate|
                candidate.decision.as_ref().map(|d| (&d.digest, *candidate))).collect();
            for object in self.cas.object_digests()? {
                if let Some(candidate) = decisions.get(&object) {
                    let reference = candidate.decision.as_ref().context("missing decision")?;
                    let bytes = self.obligation_object_bytes(reference)?;
                    if !historical_seal(reference, &bytes).is_some_and(|(id, digest)|
                        id == candidate.step_id && digest == candidate.digest)
                    {
                        wanted.find(&bytes, &mut cas_referenced);
                    } else {
                        let mut value: serde_json::Value = serde_json::from_slice(&bytes)?;
                        value.as_object_mut().context("decision object")?.remove("input_plan_ref");
                        wanted.find(&serde_json::to_vec(&value)?, &mut cas_referenced);
                    }
                } else {
                    self.cas.digest_matches(&object, &wanted, &mut cas_referenced)?;
                }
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

/// The step row independently roots S0 until retirement. A decision's copy
/// records identity only, except when terminal obligation validation needs
/// the actual snapshot. Unknown schemas and repeated references stay strong.
pub(crate) fn historical_seal(reference: &ObjectRef, bytes: &[u8]) -> Option<(String, Digest)> {
    if reference.codec.name != "StepDecision" || reference.store_namespace != "decisions" { return None; }
    let decision: StepDecision = serde_json::from_slice(bytes).ok()?;
    if !crate::channel::ADMITTED_DECISION_SCHEMA_VERSIONS.contains(&decision.schema_version)
        || !crate::subject_state::obligation_requests(&decision).ok()?.is_empty()
        || serde_json::to_vec(&decision).ok()? != bytes { return None; }
    let digest = decision.input_plan_ref.digest;
    let text = std::str::from_utf8(bytes).ok()?;
    (text.matches(&digest.0).count() == 1).then(|| (decision.step_id.to_string(), digest))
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
                let mut value: serde_json::Value = serde_json::from_str(&row.get::<_, String>("data")?)?;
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
            digest: digest.clone(), decision: None,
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
            step_id: format!("step-{n}"), branch_id: "branch".into(), decision: None,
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
        let plans = seed_plans(&store, 3)?;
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

    fn seed_plans(store: &Store, count: u64) -> Result<Vec<ObjectRef>> {
        let branch = shenko_types::ids::BranchId::new();
        let mut plans = Vec::new();
        for step_no in 1..=count {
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
        Ok(plans)
    }

    #[test]
    fn shutdown_watermark_yields_to_writers_and_caps_one_pass() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("gc.db"), dir.path().join("cas"))?;
        let plans = seed_plans(&store, 130)?;
        assert!(store.maintain_retired_objects(0)?.is_none());
        assert!(store.maintain_retired_objects(67)?.is_none());
        let writer = crate::roots::CasWriteLease::acquire(store.cas.base())?;
        assert!(store.maintain_retired_objects(66).is_err());
        drop(writer);
        let report = store.maintain_retired_objects(66)?.context("maintenance due")?;
        assert_eq!((report.candidates, report.released), (64, 64));
        assert!(store.maintain_retired_objects(66)?.is_none());
        assert!(plans[64..].iter().all(|plan| store.cas.object_exists(&plan.digest)));
        Ok(())
    }

    #[test]
    fn unknown_dispatched_and_live_plans_are_never_retired() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("gc.db"), dir.path().join("cas"))?;
        let plans = seed_plans(&store, 5)?;
        {
            let conn = store.ledger.conn.lock();
            for (number, state, kind) in [(1, "terminal", "unknown"), (2, "dispatched", "unknown"),
                (4, "terminal", "provider_terminal")] {
                let data = serde_json::json!({"state": state, "terminal":{"outcome":{"termination":{"kind":kind}}}});
                conn.execute("INSERT INTO subject_request_attempts SELECT step_id,'a',step_id,'attempt',NULL,
                    json_quote(?2),'plan','payload','provider',?3,1,1 FROM subject_steps WHERE step_no=?1",
                    params![number, state, data.to_string()])?;
            }
            conn.execute("UPDATE subject_steps SET state='awaiting_model',data=json_set(data,'$.state','awaiting_model') WHERE step_no=3", [])?;
        }
        let report = store.reclaim_retired_objects(&ObjectGcPolicy { retain_recent_steps: 1, ..Default::default() })?;
        assert_eq!((report.retired, report.released), (1, 1));
        for (index, plan) in plans.iter().enumerate() {
            assert_eq!(store.cas.object_exists(&plan.digest), index != 3);
        }
        Ok(())
    }
}
