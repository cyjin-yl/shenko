//! Concurrency regression for the S1 seal window (production 7fa2c696).
//!
//! Between the capture rollback and the final BEGIN IMMEDIATE a seal takes
//! seconds on a slow disk, and background writers commit on the same database
//! the whole time. A moved seal witness only invalidates the sealed plan when
//! it also moved what the plan was computed from: a row or range its
//! application checks again, or the commit number it was given. A writer on
//! this ledger's own connection takes that number like any other writer would,
//! so every bounded attempt loses it and exhausts into the exact transient
//! `prepared step transition snapshot kept changing` Conflict, with no partial
//! prepared row and no commit line out of order. The durable ResultRecorded
//! step is still valid: the same commit must land exactly once once the
//! competing writer stops.
//!
//! The CAS seal hook installs the writer deterministically at exactly that
//! window (S1 commits seal synchronously on the commit thread), so the test is
//! not a timing lottery.
#![cfg(feature = "test-support")]

use anyhow::{Context as _, Result};
use shenko_store::{Store, is_s1_snapshot_conflict};
use shenko_types::authority::{
    CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider,
    CommitAuthorityStamp,
};
use shenko_types::error::ShenkoError;
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use shenko_types::store::WriteBatch;
use shenko_types::subject::{SubjectBranchHead, SubjectStep, SubjectStepState};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

#[path = "support/subject_genesis.rs"]
mod subject_genesis;
#[path = "support/canonical_subject.rs"]
mod canonical_subject;
use canonical_subject::{committed_candidate_with, recorded_result_with_docket};
use subject_genesis::initialize_subject_in_with_route;

struct Guard(CommitAuthorityStamp);
impl CommitAuthorityGuard for Guard {
    fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
}

/// An isolated-branch authority: `prepare` returns no quorum grant, so the
/// local Store transaction orders the action. Only the stamp matters here.
struct QuietAuthority {
    stamp: CommitAuthorityStamp,
}
impl CommitAuthorityProvider for QuietAuthority {
    fn source_id(&self) -> &str { &self.stamp.source_id }
    fn prepare(
        &self,
        _admission: &CommitAdmission,
    ) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
        Ok(None)
    }
    fn acquire(
        &self,
        _grant: Option<&CommitAuthorityGrant>,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        Ok(Box::new(Guard(self.stamp.clone())))
    }
}

struct Fixture {
    // The directory must outlive the fixture: the ledger is inspected by path.
    _directory: tempfile::TempDir,
    store: Arc<Store>,
    db: PathBuf,
    agent: EntityId,
    head: SubjectBranchHead,
    candidate: SubjectStep,
    successor: EntityId,
}

/// A durable ResultRecorded step with its commit authority bound, ready for
/// `commit_step_and_advance_head` to take the prepared seal window.
fn fixture() -> Result<Fixture> {
    let directory = tempfile::tempdir()?;
    let db = directory.path().join("store.db");
    let store = Arc::new(Store::open(db.clone(), directory.path().join("cas"))?);
    let agent = initialize_subject_in_with_route(&store, b"{}", None)?;
    let (head, _) = store.load_subject(agent)?;
    let stamp = CommitAuthorityStamp {
        source_id: "seal-witness-fixture".into(),
        holder_id: EntityId::new(),
        subject_id: agent,
        branch_id: head.branch_id.clone(),
        revision: Digest::blake3(b"seal-witness"),
    };
    store.attach_commit_authority(Arc::new(QuietAuthority { stamp }))?;
    // Activation advances the branch head and the planned step; the step is
    // recorded against the head it returns, and that head is what the commit
    // is checked against.
    store.activate_runtime_authority(&head)?;
    let (head, step) = store.load_subject(agent)?;
    let successor = EntityId::new();
    let recorded = recorded_result_with_docket(&store, &head, step, None, &[])?;
    let candidate = committed_candidate_with(&store, recorded, successor, vec![]);
    Ok(Fixture { _directory: directory, store, db, agent, head, candidate, successor })
}

/// The step committed exactly once with its successor and the same sealed
/// result (no repeated inference).
fn assert_committed_once(fixture: &Fixture) -> Result<()> {
    let (head, step) = fixture.store.load_subject(fixture.agent)?;
    assert_eq!(head.committed_step_no, 1);
    assert_eq!(head.next_step_id, fixture.successor);
    assert_eq!(step.step_id, fixture.successor);
    assert_eq!(step.state, SubjectStepState::Planned);
    let decisions = fixture.store.committed_decisions_after(fixture.agent, 0, None, 8)?;
    assert_eq!(decisions.len(), 1, "S1 landed exactly once");
    let (_, committed, decision) = &decisions[0];
    assert_eq!(committed.step_id, fixture.candidate.step_id);
    assert_eq!(
        decision.model_result_ref.as_ref().map(|reference| &reference.digest),
        fixture.candidate.model_result_ref.as_ref().map(|reference| &reference.digest),
        "the same sealed result committed; inference was not repeated"
    );
    Ok(())
}

/// A writer on this ledger's own connection commits inside the seal window
/// and takes the number the sealed plan was given. Every bounded attempt loses
/// it and exhausts into the exact transient conflict, leaving no partial
/// prepared row and no commit line out of order; the same commit then lands
/// once the competing writer stops.
#[test]
fn a_writer_inside_the_seal_window_takes_the_planned_commit_number_and_the_commit_lands_once() -> Result<()> {
    let fixture = fixture()?;
    let writes = Arc::new(AtomicU32::new(0));
    let hook_store = Arc::clone(&fixture.store);
    let hook_writes = Arc::clone(&writes);
    shenko_store::test_support::set_cas_seal_hook(Some(Arc::new(move |codec: &str| {
        if codec != "store-s1-transition" { return; }
        let ordinal = hook_writes.fetch_add(1, Ordering::SeqCst);
        if ordinal < 4 {
            // The production contention: a background writer on the Store's
            // own connection commits while the plan is sealed.
            hook_store.commit(WriteBatch::new()).expect("ordinary writer blocked");
        }
    })));
    let error = fixture
        .store
        .commit_step_and_advance_head(&fixture.candidate, &fixture.head, fixture.successor)
        .err()
        .context("a writer inside the seal window exhausts the bounded attempts")?;
    shenko_store::test_support::set_cas_seal_hook(None);
    assert!(
        is_s1_snapshot_conflict(&error),
        "the exact transient conflict identifies the retryable window: {error}"
    );
    assert_eq!(
        writes.load(Ordering::SeqCst), 4,
        "every bounded attempt observed the competing commit"
    );
    assert!(
        !fixture.store.has_prepared_step_transition(&fixture.head)?,
        "exhausted attempts leave no partial prepared row"
    );
    // A plan that lost its number never commits it later: the ledger stays
    // strictly increasing for readers that follow commit_seq or MAX(seq).
    let ledger = rusqlite::Connection::open(&fixture.db)?;
    let seqs: Vec<i64> = ledger
        .prepare("SELECT seq FROM commit_lines ORDER BY rowid")?
        .query_map([], |row| row.get(0))?
        .collect::<rusqlite::Result<Vec<i64>>>()?;
    assert!(
        seqs.windows(2).all(|pair| pair[0] < pair[1]),
        "commit lines are appended in strictly increasing order: {seqs:?}"
    );
    fixture
        .store
        .commit_step_and_advance_head(&fixture.candidate, &fixture.head, fixture.successor)
        .context("the same commit lands once the competing writer stops")?;
    assert_committed_once(&fixture)
}
