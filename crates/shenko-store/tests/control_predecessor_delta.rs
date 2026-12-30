//! Scoped control predecessor (codec 4) proofs.
//!
//! The predecessor an admission orders proves the action's own read scope.
//! These journeys check the three properties that replaced the whole-library
//! snapshot: the proof does not grow with the object library, a receiver learns
//! what it lacks with point lookups instead of a whole-table scan, and it
//! reconstructs the admitted read scope from the shipped closure alone.


use anyhow::{Context, Result};
use shenko_store::store::Store;
use shenko_types::authority::{CommitAdmission, CommitAdmissionObject};
use shenko_types::ids::EntityId;
use shenko_types::object::{Digest, ObjectRef};
use shenko_types::task::TaskRecord;

#[path = "support/subject_genesis.rs"]
mod subject_genesis;

fn tmp_dir(label: &str) -> Result<(tempfile::TempDir, Store)> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("store.db"), dir.path().join("cas"))?;
    let _ = label;
    Ok((dir, store))
}

fn admission(
    _store: &Store, head: &shenko_types::subject::SubjectBranchHead, payload_ref: ObjectRef,
) -> Result<CommitAdmission> {
    Ok(CommitAdmission {
        schema_version: 1,
        subject_id: head.agent_id,
        branch_id: head.branch_id.clone(),
        conflict_key: "test/scoped-predecessor".into(),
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

/// Seal `count` opaque objects that no subject row references. They are the
/// "rest of the object library": a predecessor and its admission closure must
/// ignore them entirely.
fn unrelated_objects(store: &Store, count: usize) -> Result<Vec<Digest>> {
    let mut digests = Vec::with_capacity(count);
    for index in 0..count {
        let body = format!("unrelated history object {index}");
        let object = store
            .cas
            .seal_object(body.as_bytes(), "application/octet-stream", "history", "raw", 1)?;
        digests.push(object.object.digest);
    }
    Ok(digests)
}

fn subject(
    store: &Store, label: &str,
) -> Result<(shenko_types::subject::SubjectBranchHead, TaskRecord)> {
    let agent = subject_genesis::initialize_subject_in_with_route(store, label.as_bytes(), None)?;
    let (head, _) = store.load_subject(agent)?;
    let task = store.get_task(head.subject_root_task_id)?.context("subject root task missing")?;
    Ok((head, task))
}

fn install(receiver: &Store, shipped: &[CommitAdmissionObject]) -> Result<()> {
    for object in shipped {
        receiver.cas.seal_object(
            &object.bytes,
            &object.reference.media_type,
            &object.reference.store_namespace,
            &object.reference.codec.name,
            object.reference.codec.major,
        )?;
    }
    Ok(())
}

/// One predecessor's root and its shipped closure are fixed by this action's
/// read scope: adding hundreds of unrelated objects to the library leaves both
/// byte counts unchanged, and none of them can enter the closure.
#[test]
fn scoped_predecessor_proof_does_not_grow_with_the_object_library() -> Result<()> {
    // One store before and after: two subjects would differ in the printed
    // length of their timestamps.
    let (_dir, store) = tmp_dir("library")?;
    let (head, task) = subject(&store, "library")?;
    let small = store.prepare_control_predecessor_for_admission(&head, std::slice::from_ref(&task), &[])?;
    let small_objects = store.admission_objects(&small)?;
    let small_root = store.cas.read_object(&small.digest)?;
    assert!(!small_objects.is_empty(), "the action's own objects still travel");

    let others = unrelated_objects(&store, 400)?;
    let large_ref = store.prepare_control_predecessor_for_admission(&head, &[task], &[])?;
    let large_objects = store.admission_objects(&large_ref)?;

    assert_eq!(small_objects.len(), large_objects.len(),
        "an admission's shipped closure must follow its read scope, not the library");
    assert_eq!(small_root.len(), store.cas.read_object(&large_ref.digest)?.len(),
        "a predecessor root's size must not grow with unrelated history");
    assert!(!large_objects.iter().any(|object| others.contains(&object.reference.digest)),
        "an unrelated object must never enter an admission closure");
    assert!(!store.admission_closure(&large_ref, |_| Ok(false))?.iter().any(|object| object.digest == others[0]),
        "an unrelated object is never something a receiver must be asked for");
    Ok(())
}

/// A receiver answers "do you hold this and everything below it". The sender
/// neither reads nor ships such a subtree; what it ships it verifies.
#[test]
fn a_held_subtree_is_neither_read_nor_shipped() -> Result<()> {
    let (_dir, store) = tmp_dir("transport")?;
    let (head, task) = subject(&store, "transport")?;
    let predecessor = store.prepare_control_predecessor_for_admission(&head, &[task], &[])?;

    let all = store.admission_closure(&predecessor, |_| Ok(false))?;
    assert!(all.len() > 1 && all[0].digest == predecessor.digest, "the root leads its own closure");
    let below = |object: &ObjectRef| Ok(object.digest != predecessor.digest);
    let hex = all[1].digest.hex();
    let path = store.cas.base().join(&hex[..2]).join(&hex[2..4]).join(hex);
    let original = std::fs::read(&path)?;
    std::fs::write(&path, vec![b'x'; original.len()])?;
    assert!(store.admission_closure(&predecessor, |_| Ok(false)).is_err(), "what would travel is verified");
    let root = store.admission_closure(&predecessor, below)?;
    assert_eq!(root.iter().map(|object| &object.digest).collect::<Vec<_>>(), [&predecessor.digest]);
    assert_eq!(store.read_admission_objects(root).collect::<Result<Vec<_>>>()?.len(), 1);
    assert!(store.admission_closure(&predecessor, |_| anyhow::bail!("receiver unavailable")).is_err());
    std::fs::write(&path, &original)?;
    Ok(())
}

/// The predecessor an admission orders is recoverable from its own closure
/// alone: after a source Store is gone, the receiver instals every shipped
/// object and inspects the root's original evidence without installing rows.
#[test]
fn chosen_admission_recovers_from_its_own_scoped_closure() -> Result<()> {
    let (_dir, source) = tmp_dir("recovery source")?;
    let (head, task) = subject(&source, "recovery")?;
    let predecessor = source.prepare_control_predecessor_for_admission(&head, std::slice::from_ref(&task), &[])?;
    let admission = admission(&source, &head, predecessor.clone())?;
    let shipped = source.admission_objects(&predecessor)?;
    assert!(!shipped.is_empty());

    let (_dir2, receiver) = tmp_dir("recovery receiver")?;
    install(&receiver, &shipped)?;
    let evidence = receiver.inspect_control_predecessor_for_admission(
        &predecessor, &admission, &[task], &[],
    )?;
    assert!(!evidence.original_source, "a foreign ledger's root is evidence, not local state");
    assert_eq!(evidence.source_ledger_id, source.ledger.ledger_id());
    assert_eq!(serde_json::to_value(&evidence.original_head)?, serde_json::to_value(&head)?);
    assert!(receiver.get_existing_agent_id()?.is_none(),
        "inspecting a predecessor installs no subject rows");
    Ok(())
}