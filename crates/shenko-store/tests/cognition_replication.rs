//! Cognition recovery replication.
//!
//! A store hands another node its real facts and the verified closure of the
//! objects they reference. The receiving store publishes nothing before the
//! whole closure arrived, keeps diverging facts on both sides and never
//! dispatches imported work.

use shenko_store::cognition::{
    CognitionAck, CognitionImportOptions, CognitionSnapshotOptions,
};
use shenko_store::memory::MemoryEntry;
use shenko_store::store::Store;
use shenko_types::commit::CommitRef;
use shenko_types::evidence::{DecodeStatus, EvidenceReceipt};
use shenko_types::ids::{
    BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision,
};
use shenko_types::identity::{IdentityProfile, IdentitySource, NamingOrigin};
use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionedRef};
use shenko_types::operation::{
    AttemptDispatchStage, AttemptRecord, AuthorityRef, EffectStatus, OperationContractRef,
    OperationRecord, OperationState,
};
use shenko_types::store::{RawInboxEvent, RawSession, RawSessionEvent, WriteBatch};
use shenko_types::subject::{
    GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
};
use shenko_types::task::{
    DispatchEligibility, ImplementationRef, TaskOwner, TaskRecord, TaskState,
};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn tmp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("shenko-cognition-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn legacy_pending(db: &Path, agent: EntityId, kind: &str, content: &str) -> EntityId {
    let id = EntityId::new();
    rusqlite::Connection::open(db).unwrap().execute(
        "INSERT INTO memory_intents
         (intent_id,agent_id,kind,scope,content,content_ref,entry_id,state,reason,created_at_ms,updated_at_ms)
         VALUES (?1,?2,?3,'personal',?4,'legacy-locator',?5,'accepted',NULL,1,1)",
        rusqlite::params![id.to_string(), agent.to_string(), kind, content, EntityId::new().to_string()],
    ).unwrap();
    id
}

#[test]
fn legacy_pending_library_reference_is_not_a_verified_recovery() {
    let dir = tmp_dir();
    let db = dir.join("old.db");
    let source = Store::open(db.clone(), dir.join("old-cas")).unwrap();
    let intent = legacy_pending(&db, EntityId::new(), "save", "");
    let mut snapshot = source.export_cognition(&CognitionSnapshotOptions::default()).unwrap();
    assert!(snapshot.manifest.gaps.iter().any(|gap| gap.blocking));

    // Old schema 2 senders did not report this missing identity as a gap.
    snapshot.manifest.schema = 2;
    // Keep this missing-binding negative fixture in its original format:
    // it has no fork/history rows and cannot declare those later classes.
    assert!(!snapshot.manifest.rows.iter().any(|row|
        matches!(row.table.as_str(), "subject_branch_forks" | "subject_head_history")));
    snapshot.manifest.fact_classes.retain(|class|
        !matches!(class.as_str(), "subject_branch_forks" | "subject_head_history"));
    snapshot.manifest.gaps.clear();
    let mut archive = Vec::new();
    snapshot.write_archive(&mut archive).unwrap();
    let receiver = Store::open(dir.join("receiver.db"), dir.join("receiver-cas")).unwrap();
    assert!(receiver.import_cognition_archive(&archive[..], &Default::default()).is_err());
    assert_eq!(receiver.memory_intent_state(intent).unwrap(), None);
    assert_conflicting_import_cannot_graft_a_binding_onto_a_legacy_intent();
    assert_binding_conflict_does_not_advance_a_partial_baseline();
    assert_conflicting_entry_is_not_exposed_or_overwritten();
}

fn assert_conflicting_import_cannot_graft_a_binding_onto_a_legacy_intent() {
    use shenko_store::MemoryIntentRecord;
    let dir = tmp_dir();
    let target_db = dir.join("target.db");
    let target = Store::open(target_db.clone(), dir.join("target-cas")).unwrap();
    let agent = EntityId::new();
    let intent = legacy_pending(&target_db, agent, "save", "");
    let source = Store::open(dir.join("source.db"), dir.join("source-cas")).unwrap();
    let body = "不同来源的正文";
    let object = source.cas.seal_object(body.as_bytes(), "text/plain", "memory", "raw", 1).unwrap().object;
    let entry_id = target.memory_intent(intent).unwrap().unwrap().record.entry_id.unwrap();
    let record = MemoryIntentRecord::accepted(intent, agent, "save", "personal", "", Some(object.locator.clone()), Some(entry_id));
    source.admit_memory_intent(&record, Some(&object)).unwrap();
    let mut source_entry = MemoryEntry::new(agent, body);
    source_entry.entry_id = entry_id;
    source_entry.kind = "note".into();
    source.commit_memory_intent(&source_entry, intent).unwrap();
    let mut archive = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut archive).unwrap();
    let outcome = target.import_cognition_archive(&archive[..], &Default::default()).unwrap();
    assert!(!outcome.ack(EntityId::new()).verified);
    let local = target.memory_intent(intent).unwrap().unwrap();
    assert!(local.content_ref.is_none(), "conflicting source binding must not attach to a legacy local intent");
    let mut wrong = MemoryEntry::new(agent, body);
    wrong.entry_id = local.record.entry_id.unwrap();
    wrong.kind = "note".into();
    assert!(target.commit_memory_intent(&wrong, intent).is_err());
    assert!(target.list_memory(10).unwrap().is_empty());
}

fn assert_binding_conflict_does_not_advance_a_partial_baseline() {
    use shenko_store::MemoryIntentRecord;
    let dir = tmp_dir();
    let db = dir.join("source.db");
    let source = Store::open(db.clone(), dir.join("source-cas")).unwrap();
    let target = Store::open(dir.join("target.db"), dir.join("target-cas")).unwrap();
    let agent = EntityId::new();
    let intent = EntityId::new();
    let entry_id = EntityId::new();
    let original = source.cas.seal_object(b"original body", "text/plain", "memory", "raw", 1).unwrap().object;
    let replacement = source.cas.seal_object(b"different body", "text/plain", "memory", "raw", 1).unwrap().object;
    let record = MemoryIntentRecord::accepted(intent, agent, "save", "personal", "", Some(original.locator.clone()), Some(entry_id));
    source.admit_memory_intent(&record, Some(&original)).unwrap();
    let options = CognitionImportOptions { peer_id: Some(EntityId::new()), ..Default::default() };
    let export = || {
        let mut bytes = Vec::new();
        source.write_cognition_archive(&Default::default(), None, &mut bytes).unwrap();
        bytes
    };
    assert!(target.import_cognition_archive(&export()[..], &options).unwrap().ack(EntityId::new()).verified);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let replace_binding = |object: &ObjectRef| {
        let data = serde_json::json!({"schema_version": 1, "content_ref": object}).to_string();
        conn.execute("UPDATE memory_intents SET content_ref=?1 WHERE intent_id=?2", rusqlite::params![object.locator, intent.to_string()]).unwrap();
        conn.execute("UPDATE memory_intent_bindings SET data=?1 WHERE intent_id=?2", rusqlite::params![data, intent.to_string()]).unwrap();
    };
    replace_binding(&replacement);
    let conflict = target.import_cognition_archive(&export()[..], &options).unwrap();
    assert!(!conflict.ack(EntityId::new()).verified);
    assert_eq!(target.memory_intent(intent).unwrap().unwrap().content_ref.unwrap().unwrap().digest, original.digest);
    assert_eq!(target.memory_intent_state(intent).unwrap().as_deref(), Some("accepted"));

    replace_binding(&original);
    let mut entry = MemoryEntry::new(agent, "original body");
    entry.entry_id = entry_id;
    entry.kind = "note".into();
    source.commit_memory_intent(&entry, intent).unwrap();
    let continued = target.import_cognition_archive(&export()[..], &options).unwrap();
    assert!(continued.ack(EntityId::new()).verified);
    assert_eq!(target.memory_intent_state(intent).unwrap().as_deref(), Some("committed"));
    assert_eq!(target.list_memory(10).unwrap()[0].content, "original body");

    conn.execute("UPDATE memory_intents SET state='accepted',reason=NULL WHERE intent_id=?1", [intent.to_string()]).unwrap();
    let rollback = target.import_cognition_archive(&export()[..], &options).unwrap();
    assert!(!rollback.ack(EntityId::new()).verified);
    assert_eq!(target.memory_intent_state(intent).unwrap().as_deref(), Some("committed"));
}

fn assert_conflicting_entry_is_not_exposed_or_overwritten() {
    use shenko_store::MemoryIntentRecord;
    let dir = tmp_dir();
    let source = Store::open(dir.join("source.db"), dir.join("source-cas")).unwrap();
    let target = Store::open(dir.join("target.db"), dir.join("target-cas")).unwrap();
    let agent = EntityId::new();
    let intent = EntityId::new();
    let entry_id = EntityId::new();
    let request = |content| MemoryIntentRecord::accepted(intent, agent, "save", "personal", content, None, Some(entry_id));
    target.admit_memory_intent(&request("local A"), None).unwrap();
    source.admit_memory_intent(&request("remote B"), None).unwrap();
    let entry = |content| {
        let mut entry = MemoryEntry::new(agent, content);
        entry.entry_id = entry_id;
        entry.kind = "note".into();
        entry
    };
    source.commit_memory_intent(&entry("remote B"), intent).unwrap();
    let mut archive = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut archive).unwrap();
    let outcome = target.import_cognition_archive(&archive[..], &Default::default()).unwrap();
    assert!(!outcome.ack(EntityId::new()).verified);
    assert!(target.list_memory(10).unwrap().is_empty());
    target.commit_memory_intent(&entry("local A"), intent).unwrap();
    assert_eq!(target.list_memory(10).unwrap()[0].content, "local A");
    assert_eq!(source.list_memory(10).unwrap()[0].content, "remote B");
}

/// A Save→Forget history binds the same `entry_id` twice: the save produced
/// the entry, the forget targets it. Archive identity validation must
/// distinguish those roles — the snapshot is complete, imports verified, and
/// the tombstone stays durable while default search/list stop surfacing the
/// entry and `memory_entry` still reads the original text back.
#[test]
fn saved_then_forgotten_entry_survives_archive_roundtrip() {
    use shenko_store::MemoryIntentRecord;
    let dir = tmp_dir();
    let source = Store::open(dir.join("source.db"), dir.join("source-cas")).unwrap();
    let agent = EntityId::new();
    let save = EntityId::new();
    let entry_id = EntityId::new();
    let forget = EntityId::new();

    let record =
        MemoryIntentRecord::accepted(save, agent, "save", "personal", "被遗忘的正文", None, Some(entry_id));
    source.admit_memory_intent(&record, None).unwrap();
    let mut entry = MemoryEntry::new(agent, "被遗忘的正文");
    entry.entry_id = entry_id;
    entry.kind = "note".into();
    source.commit_memory_intent(&entry, save).unwrap();

    let forget_record =
        MemoryIntentRecord::accepted(forget, agent, "forget", "personal", "", None, Some(entry_id));
    source.admit_memory_intent(&forget_record, None).unwrap();
    source.commit_memory_forget(forget).unwrap();
    assert!(source.memory_entry(entry_id).unwrap().unwrap().deleted);

    let snapshot = source.export_cognition(&CognitionSnapshotOptions::default()).unwrap();
    assert!(
        !snapshot.manifest.gaps.iter().any(|gap| gap.blocking),
        "a forget targeting its producer's entry is not a shared identity: {:?}",
        snapshot.manifest.gaps
    );
    let mut archive = Vec::new();
    snapshot.write_archive(&mut archive).unwrap();

    let receiver = Store::open(dir.join("receiver.db"), dir.join("receiver-cas")).unwrap();
    let outcome = receiver
        .import_cognition_archive(&archive[..], &CognitionImportOptions::default())
        .unwrap();
    assert!(outcome.conflicts.is_empty(), "verified import: {:?}", outcome.conflicts);
    assert_eq!(receiver.memory_intent_state(forget).unwrap().as_deref(), Some("committed"));
    assert!(receiver.search_memory("被遗忘", 10).unwrap().is_empty());
    assert!(receiver.list_memory(10).unwrap().is_empty());
    let kept = receiver.memory_entry(entry_id).unwrap().expect("forgotten entry stays durable");
    assert!(kept.deleted);
    assert_eq!(kept.content, "被遗忘的正文");
}

/// Distinct parts of one message survive a real archive, replay and reopen.
/// A divergent part rejects the whole message, including its other part,
/// even when the same peer previously delivered the local baseline.
#[test]
fn output_part_identities_survive_archive_roundtrip_and_atomic_conflict() {
    use shenko_store::output_parts::{OutputPart, OutputPartAdmission, OutputPartKind};

    let dir = tmp_dir();
    let source = Store::open(dir.join("source.db"), dir.join("source-cas")).unwrap();
    let agent = EntityId::new();
    let first = OutputPart {
        stream_id: EntityId::new(),
        request_id: EntityId::new(),
        attempt_id: EntityId::new(),
        message_id: EntityId::new(),
        part_id: "text/0".into(),
        part_revision: "1".into(),
        chunk_seq: 0,
        content: "第一部分\nexact bytes 🦀".into(),
        kind: OutputPartKind::PublicText,
        terminal: true,
    };
    let second = OutputPart {
        part_id: "text/1".into(),
        content: "第二部分\nother bytes".into(),
        ..first.clone()
    };
    for part in [&first, &second] {
        assert!(matches!(
            source.append_output_part(agent, part).unwrap(),
            OutputPartAdmission::Appended(_)
        ));
    }

    let snapshot = source.export_cognition(&CognitionSnapshotOptions::default()).unwrap();
    assert!(!snapshot.manifest.gaps.iter().any(|gap| gap.blocking));
    let rows: Vec<_> = snapshot.manifest.rows.iter()
        .filter(|row| row.table == "subject_output_parts")
        .collect();
    assert_eq!(rows.len(), 2);
    for (row, part) in rows.iter().zip([&first, &second]) {
        let expected_key = [
            agent.to_string(), part.stream_id.to_string(), part.message_id.to_string(),
            part.part_id.clone(), part.chunk_seq.to_string(),
        ].join("\u{1f}");
        assert_eq!(row.key, expected_key);
        assert_eq!(row.value("part_id"), Some(part.part_id.as_str()));
        assert_eq!(row.value("content"), Some(part.content.as_str()));
    }
    let mut archive = Vec::new();
    snapshot.write_archive(&mut archive).unwrap();
    let options = CognitionImportOptions {
        peer_id: Some(EntityId::new()),
        ..Default::default()
    };
    let receiver_db = dir.join("receiver.db");
    let receiver_cas = dir.join("receiver-cas");
    let receiver = Store::open(receiver_db.clone(), receiver_cas.clone()).unwrap();
    let imported = receiver.import_cognition_archive(&archive[..], &options).unwrap();
    assert!(imported.ack(EntityId::new()).verified, "{:?}", imported.conflicts);
    let read_parts = |store: &Store| {
        let mut parts = store.output_parts_after(agent, None, 10).unwrap();
        parts.sort_by(|a, b| a.part.part_id.cmp(&b.part.part_id));
        parts
    };
    let received = read_parts(&receiver);
    assert_eq!(received.len(), 2);
    assert_eq!(received[0].part, first);
    assert_eq!(received[1].part, second);
    let positions: Vec<_> = received.iter().map(|stored| stored.commit).collect();

    let replay = receiver.import_cognition_archive(&archive[..], &options).unwrap();
    assert!(replay.ack(EntityId::new()).verified);
    assert_eq!(replay.inserted, 0);
    assert_eq!(replay.updated, 0);
    assert_eq!(read_parts(&receiver).len(), 2);
    for (part, position) in [&first, &second].into_iter().zip(&positions) {
        match receiver.append_output_part(agent, part).unwrap() {
            OutputPartAdmission::Replayed(commit) => assert_eq!(commit, *position),
            _ => panic!("archive replay must retain the original receiver commit"),
        }
    }
    drop(receiver);
    let mut receiver = Store::open(receiver_db.clone(), receiver_cas.clone()).unwrap();
    let reopened = read_parts(&receiver);
    assert_eq!(reopened.len(), 2);
    assert_eq!(reopened[0].part, first);
    assert_eq!(reopened[1].part, second);
    assert_eq!(reopened.iter().map(|stored| stored.commit).collect::<Vec<_>>(), positions);

    // This peer already supplied the receiver's baseline. A second real
    // source supplies a new sibling before a divergent existing identity;
    // neither that sibling nor any baseline change may escape the unit.
    let baselines = || {
        let conn = rusqlite::Connection::open(&receiver_db).unwrap();
        let mut statement = conn.prepare(
            "SELECT entity_key,row_values,updated_at FROM cognition_baselines
             WHERE peer_id=?1 AND table_name='subject_output_parts' ORDER BY entity_key",
        ).unwrap();
        statement.query_map([options.peer_id.unwrap().to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
        }).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap()
    };
    let original_baselines = baselines();
    assert_eq!(original_baselines.len(), 2);
    let divergent = Store::open(dir.join("divergent.db"), dir.join("divergent-cas")).unwrap();
    let sibling = OutputPart {
        part_id: "text/-1".into(),
        content: "new sibling must remain unpublished".into(),
        ..first.clone()
    };
    let replacement = OutputPart {
        content: "same identity, different source bytes".into(),
        ..first.clone()
    };
    for part in [&sibling, &replacement] {
        assert!(matches!(
            divergent.append_output_part(agent, part).unwrap(),
            OutputPartAdmission::Appended(_)
        ));
    }
    let mut divergent_archive = Vec::new();
    divergent.write_cognition_archive(&Default::default(), None, &mut divergent_archive).unwrap();
    for _ in 0..2 {
        let outcome = receiver.import_cognition_archive(&divergent_archive[..], &options).unwrap();
        assert!(!outcome.ack(EntityId::new()).verified);
        assert_eq!(outcome.inserted, 0);
        assert_eq!(outcome.updated, 0);
        assert_eq!(outcome.conflicts.iter()
            .filter(|conflict| conflict.table == "subject_output_parts").count(), 2);
        assert_eq!(baselines(), original_baselines, "refusal must retain all baseline bytes and timestamps");
        drop(receiver);
        receiver = Store::open(receiver_db.clone(), receiver_cas.clone()).unwrap();
        let kept = read_parts(&receiver);
        assert_eq!(kept.len(), 2, "a rejected message must not publish its new sibling");
        assert_eq!(kept[0].part, first);
        assert_eq!(kept[1].part, second);
        assert_eq!(kept.iter().map(|stored| stored.commit).collect::<Vec<_>>(), positions);
        assert_eq!(baselines(), original_baselines, "reopen must preserve the original baselines");
    }
    let replay = receiver.import_cognition_archive(&archive[..], &options).unwrap();
    assert!(replay.ack(EntityId::new()).verified);
    assert_eq!(replay.inserted, 0);
    assert_eq!(replay.updated, 0);
    for (part, position) in [&first, &second].into_iter().zip(&positions) {
        match receiver.append_output_part(agent, part).unwrap() {
            OutputPartAdmission::Replayed(commit) => assert_eq!(commit, *position),
            _ => panic!("refused replacement must retain the original receiver commit"),
        }
    }

    // The first part sorts before the conflicting second part. If the
    // message savepoint leaked partial inserts, it would appear here.
    let conflicting = Store::open(dir.join("conflict.db"), dir.join("conflict-cas")).unwrap();
    let local = OutputPart { content: "receiver's original bytes".into(), ..second.clone() };
    assert!(matches!(
        conflicting.append_output_part(agent, &local).unwrap(),
        OutputPartAdmission::Appended(_)
    ));
    for _ in 0..2 {
        let outcome = conflicting.import_cognition_archive(&archive[..], &options).unwrap();
        assert!(!outcome.ack(EntityId::new()).verified);
        assert_eq!(outcome.conflicts.iter()
            .filter(|conflict| conflict.table == "subject_output_parts").count(), 2);
        let kept = read_parts(&conflicting);
        assert_eq!(kept.len(), 1, "a rejected message must not publish its other part");
        assert_eq!(kept[0].part, local);
    }
}

/// An entry, its producing save and the forget that targets it reconcile as
/// one conflict unit: when the receiver settled the same forget request as
/// `failed` while the source committed it, the divergent terminal refuses the
/// whole unit — the rejected forget must not publish its tombstone through
/// the unchanged save parent, and the producer's committed identity and the
/// receiver's terminal decision are both kept.
#[test]
fn a_rejected_forget_cannot_tombstone_its_shared_entry() {
    use shenko_store::MemoryIntentRecord;
    let dir = tmp_dir();
    let source = Store::open(dir.join("source.db"), dir.join("source-cas")).unwrap();
    let receiver = Store::open(dir.join("receiver.db"), dir.join("receiver-cas")).unwrap();
    let agent = EntityId::new();
    let save = EntityId::new();
    let entry_id = EntityId::new();
    let forget = EntityId::new();

    // Source: save produces the entry, then a forget request targets it.
    let record = MemoryIntentRecord::accepted(
        save, agent, "save", "personal", "将被裁决的正文", None, Some(entry_id),
    );
    source.admit_memory_intent(&record, None).unwrap();
    let mut entry = MemoryEntry::new(agent, "将被裁决的正文");
    entry.entry_id = entry_id;
    entry.kind = "note".into();
    source.commit_memory_intent(&entry, save).unwrap();
    let forget_record = MemoryIntentRecord::accepted(
        forget, agent, "forget", "personal", "", None, Some(entry_id),
    );
    source.admit_memory_intent(&forget_record, None).unwrap();

    // Receiver verifies the accepted state: entry live, forget pending.
    let mut first = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut first).unwrap();
    let accepted = receiver
        .import_cognition_archive(&first[..], &CognitionImportOptions::default())
        .unwrap();
    assert!(accepted.conflicts.is_empty(), "accepted state import: {:?}", accepted.conflicts);
    assert_eq!(receiver.memory_intent_state(forget).unwrap().as_deref(), Some("accepted"));

    // The same request diverges: receiver fails it, source commits it.
    assert_eq!(
        receiver.fail_memory_intent(forget, "worker refused").unwrap(),
        shenko_store::MemoryIntentFailure::Failed,
    );
    source.commit_memory_forget(forget).unwrap();

    // The follow-up archive carries the committed tombstone through the same
    // entry the save still produces. Reconciliation must keep the receiver's
    // terminal decision and every fact it protected.
    let mut second = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut second).unwrap();
    let outcome = receiver
        .import_cognition_archive(&second[..], &CognitionImportOptions::default())
        .unwrap();
    assert!(!outcome.conflicts.is_empty(), "a divergent terminal must stay explicit");

    let entry_after = receiver
        .memory_entry(entry_id)
        .unwrap()
        .expect("the rejected unit publishes no partial row");
    assert!(
        !entry_after.deleted,
        "a rejected forget cannot hide the entry through its save parent"
    );
    assert_eq!(entry_after.content, "将被裁决的正文");
    assert_eq!(receiver.list_memory(10).unwrap().len(), 1);
    assert!(!receiver.search_memory("裁决", 10).unwrap().is_empty());
    assert_eq!(
        receiver.memory_intent_state(forget).unwrap().as_deref(),
        Some("failed"),
        "the local terminal decision is kept"
    );
    assert_eq!(
        receiver.memory_intent_state(save).unwrap().as_deref(),
        Some("committed"),
        "the producer identity survives the refused unit"
    );
    let recorded = receiver.cognition_conflicts(10).unwrap();
    assert!(
        recorded.iter().any(|conflict| conflict.key == forget.to_string()),
        "the refused forget must be named: {recorded:?}"
    );
}

fn version_ref(name: &str) -> VersionedRef {
    VersionedRef {
        artifact: ArtifactRef {
            digest: Digest::blake3(name.as_bytes()),
            locator: format!("file://{name}"),
        },
        symbol: name.to_string(),
        schema: SchemaRef {
            name: name.to_string(),
            major: 1,
            digest: Digest::blake3(name.as_bytes()),
        },
    }
}

struct Seeded {
    store: Arc<Store>,
    db_path: PathBuf,
    agent_id: EntityId,
    genesis_id: EntityId,
    session_id: EntityId,
    inbox_event_id: EntityId,
    task_id: EntityId,
    operation_id: EntityId,
    attempt_id: EntityId,
    home: ObjectRef,
    checkpoint: ObjectRef,
}

/// A store that holds the facts a recovering self needs: identity, subject
/// genesis, raw history, a task, an operation with an unknown effect, the
/// attempt that was armed for it and the receipt that observed it.
fn seeded_store() -> Seeded {
    let dir = tmp_dir();
    let db_path = dir.join("a.db");
    let store = Arc::new(Store::open(db_path.clone(), dir.join("cas")).unwrap());

    let home = store
        .cas
        .seal_object(b"home manifest bytes", "application/json", "seed", "json", 1)
        .unwrap()
        .object;
    let checkpoint = store
        .cas
        .seal_object(b"checkpoint body", "text/plain", "checkpoints", "raw", 1)
        .unwrap()
        .object;
    let input = store
        .cas
        .seal_object(b"task input", "text/plain", "inputs", "raw", 1)
        .unwrap()
        .object;
    let receipt_raw = store
        .cas
        .seal_object(b"provider said maybe", "text/plain", "evidence", "raw", 1)
        .unwrap()
        .object;

    let agent_id = EntityId::new();
    let genesis_id = EntityId::new();
    let branch_id = BranchId::new();
    let first_step_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let genesis_commit = CommitRef::new(ledger_id, LedgerSeq(0));

    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent_id,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: home.clone(),
        initial_profile_ref: home.clone(),
        home_manifest_ref: home.clone(),
        bootstrap_event_ref: home.clone(),
        created_commit: genesis_commit,
    };
    let head = SubjectBranchHead { branch_origin: None,
        agent_id,
        branch_id: branch_id.clone(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration::default(),
        genesis_ref: GenesisRef {
            ledger_id,
            genesis_id,
        },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: genesis_commit,
        next_step_id: first_step_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first_step = SubjectStep {
        step_id: first_step_id,
        branch_id,
        step_no: 1,
        expected_parent_commit: genesis_commit,
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration::default(),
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
    let root_task = shenko_types::task::TaskRecord::subject_root(
        head.subject_root_task_id,
        agent_id,
        input.clone(),
        genesis_commit,
    );
    store
        .initialize_genesis(&genesis, &head, &first_step, &root_task)
        .unwrap();
    store
        .initialize_identity(&IdentityProfile {
            agent_id,
            revision: 1,
            display_name: Some("Recovering Self".into()),
            naming: NamingOrigin::UserGiven,
            soul: Some("keep the thread".into()),
            personality: None,
            source: IdentitySource::Genesis,
            created_at: chrono::Utc::now(),
            provenance: None,
        })
        .unwrap();

    let commit = CommitRef::new(ledger_id, LedgerSeq(1));
    let session_id = EntityId::new();
    let inbox_event_id = EntityId::new();
    let task_id = EntityId::new();
    let operation_id = EntityId::new();
    let attempt_id = EntityId::new();

    let task = TaskRecord {
        record_schema_version: 1,
        task_id,
        task_revision: TaskRevision(0),
        record_revision: RecordRevision(0),
        agent_id,
        conversation_id: agent_id,
        owner: TaskOwner::Task { id: agent_id },
        background: false,
        kind: "delegation".into(),
        definition_version: 1,
        implementation_ref: ImplementationRef {
            plugin_id: EntityId::nil(),
            artifact_digest: Digest::blake3(b"delegation implementation"),
            registry_revision: 1,
        },
        input_ref: input.clone(),
        state: TaskState::Pending {
            checkpoint_ref: Some(checkpoint.clone()),
        },
        abort_request: None,
        memos: serde_json::Map::new(),
        residual_case_ids: vec![],
        created_by_step_id: None,
        dispatch_eligibility: DispatchEligibility::Ready,
        no_progress_crashes: 0,
        first_run_at: None,
        terminal_at: None,
        created_commit: commit,
        updated_commit: commit,
    };
    let operation = OperationRecord {
        record_schema_version: 1,
        operation_id,
        record_revision: RecordRevision(0),
        task_id,
        logical_key: "send-report".into(),
        operation_name: "test.send".into(),
        input_schema_version: 1,
        output_schema_version: 1,
        final_input_ref: input.clone(),
        input_digest: Digest::blake3(b"task input"),
        contract_ref: OperationContractRef {
            plugin_id: EntityId::nil(),
            artifact_digest: Digest::blake3(b"contract"),
            contract_digest: Digest::blake3(b"contract digest"),
            receipt_reader_ref: version_ref("receipt-reader"),
        },
        resource_bindings_ref: input.clone(),
        authority_ref: AuthorityRef {
            delegation_id: EntityId::new(),
            delegation_revision: RecordRevision(0),
            decision_ref: EntityId::new(),
        },
        acceptance_predicate_ref: input.clone(),
        retry_contract_ref: input,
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
    let attempt = AttemptRecord {
        record_schema_version: 1,
        attempt_id,
        operation_id,
        attempt_no: 1,
        invocation_id: EntityId::new(),
        worker_id: EntityId::new(),
        node_id: EntityId::new(),
        epoch: ControllerEpoch(1),
        implementation_ref: version_ref("provider"),
        dispatch_stage: AttemptDispatchStage::Armed,
        armed_commit: commit,
        provider_handle: None,
        provider_idempotency: None,
        transport_ref: None,
        started_at: None,
        last_observed_at: None,
        final_receipt_id: None,
    };
    let receipt = EvidenceReceipt {
        record_schema_version: 1,
        receipt_id: EntityId::new(),
        operation_id: Some(operation_id),
        attempt_id: Some(attempt_id),
        source_id: "test".into(),
        source_instance_id: "test".into(),
        source_event_key: None,
        producer_epoch: None,
        producer_schema_version: None,
        raw_ref: receipt_raw,
        decoder_ref: None,
        decode_status: DecodeStatus::Uninterpreted,
        observation_level: None,
        normalized_ref: None,
        observed_at: None,
        received_commit: commit,
    };

    let mut batch = WriteBatch::new();
    batch.raw_session_upserts.push(RawSession {
        session_id,
        agent_id,
        started_at: "2026-10-26T00:00:00Z".into(),
        data: "{}".into(),
    });
    batch.session_event_upserts.push(RawSessionEvent {
        event_id: EntityId::new(),
        session_id,
        seq: 1,
        event_type: "message".into(),
        role: "user".into(),
        data: "{\"text\":\"记得这条未竟的工作\"}".into(),
    });
    batch.inbox_event_upserts.push(RawInboxEvent {
        event_id: inbox_event_id,
        agent_id,
        source: "user".into(),
        kind: "message".into(),
        payload_json: "{\"text\":\"还没处理的用户输入\"}".into(),
        received_at_ms: 1_800_000_000_000,
    });
    batch.task_upserts.push(task);
    batch.operation_upserts.push(operation);
    batch.attempt_upserts.push(attempt);
    batch.evidence_upserts.push(receipt);
    store.commit(batch).unwrap();

    Seeded {
        store,
        db_path,
        agent_id,
        genesis_id,
        session_id,
        inbox_event_id,
        task_id,
        operation_id,
        attempt_id,
        home,
        checkpoint,
    }
}

#[test]
fn receiving_store_reads_the_real_facts_after_import() {
    let a = seeded_store();
    let memory = tmp_dir();
    std::fs::write(memory.join("note.md"), "memory body").unwrap();

    let options = CognitionSnapshotOptions {
        memory_root: Some(memory.clone()),
        ..Default::default()
    };
    let mut archive: Vec<u8> = Vec::new();
    let receipt = a
        .store
        .write_cognition_archive(&options, None, &mut archive)
        .unwrap();
    assert!(
        receipt.complete,
        "the fixture closure must be complete: {:?}",
        receipt.gaps
    );
    assert!(receipt.objects > 0, "the referenced objects travel with it");
    assert_eq!(receipt.files, 1);

    let b_dir = tmp_dir();
    let b_memory = tmp_dir();
    let b = Store::open(b_dir.join("shenko.db"), b_dir.join("cas")).unwrap();
    let import_options = CognitionImportOptions { memory_root: Some(b_memory.clone()), ..Default::default() };
    let prepared = b.prepare_cognition_import(&archive[..], &import_options).unwrap();
    assert!(b.latest_identity(a.agent_id).unwrap().is_none(), "verified bytes are not installed facts");
    assert!(!b_memory.join("note.md").exists());
    // A prepared archive is bound to the original receiver, not just to its
    // shared content store. It carries no transferable mutation capability.
    let other = Store::open(b_dir.join("other.db"), b_dir.join("cas")).unwrap();
    assert!(other.apply_prepared_cognition_import_under(prepared, None).is_err());
    assert!(other.latest_identity(a.agent_id).unwrap().is_none());
    let prepared = b.prepare_cognition_import(&archive[..], &import_options).unwrap();
    let live_event = EntityId::new();
    let mut batch = WriteBatch::new();
    batch.inbox_event_upserts.push(RawInboxEvent {
        event_id: live_event, agent_id: a.agent_id, kind: "message".into(), source: "live-im".into(),
        payload_json: "{\"text\":\"accepted while recovery bytes are prepared\"}".into(), received_at_ms: 1,
    });
    b.commit(batch).expect("prepared import owns no installed mutation permit");
    let outcome = b.apply_prepared_cognition_import_under(prepared, None).unwrap();
    assert!(outcome.inserted > 0);
    assert!(outcome.conflicts.is_empty());
    assert_eq!(outcome.verified_objects, receipt.objects);
    drop(b);

    // The facts survive a reopen: this is recovery data, not a live session.
    let b = Store::open(b_dir.join("shenko.db"), b_dir.join("cas")).unwrap();
    assert_eq!(rusqlite::Connection::open(b_dir.join("shenko.db")).unwrap()
        .query_row("SELECT count(*) FROM inbox_events WHERE event_id=?1", [live_event.to_string()], |row| row.get::<_, i64>(0)).unwrap(), 1,
        "publication preserves an IM accepted after archive preparation");
    let identity = b
        .latest_identity(a.agent_id)
        .unwrap()
        .expect("the identity arrived");
    assert_eq!(identity.display_name.as_deref(), Some("Recovering Self"));
    assert_eq!(identity.soul.as_deref(), Some("keep the thread"));

    let genesis = b
        .get_subject_genesis(a.agent_id)
        .unwrap()
        .expect("the genesis arrived");
    assert_eq!(genesis.genesis_id, a.genesis_id);
    let (head, step) = b.load_subject(a.agent_id).unwrap();
    assert_eq!(head.committed_step_no, 0);
    assert_eq!(step.step_no, 1);

    let events = b
        .session_events_range(a.session_id, 0, i64::MAX)
        .unwrap();
    assert_eq!(events.len(), 1);
    assert!(events[0].data.contains("记得"));

    // A pending input is recovery data: it arrives still pending.
    let inbox: (i64, String) = rusqlite::Connection::open(b_dir.join("shenko.db"))
        .unwrap()
        .query_row(
            "SELECT consumed,data FROM inbox_events WHERE event_id=?1",
            [a.inbox_event_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(inbox.0, 0, "a pending input must stay pending");
    assert!(inbox.1.contains("还没处理"));

    // The subject keeps its own genesis, and the provenance says where it
    // came from, so the runtime never compares a foreign home manifest.
    let origin = b
        .cognition_subject_origin(a.agent_id)
        .unwrap()
        .expect("the imported subject has a provenance");
    assert_eq!(origin.source_ledger_id, a.store.ledger.ledger_id());
    assert_eq!(origin.genesis_id, a.genesis_id);
    assert_eq!(origin.fingerprint, receipt.fingerprint);

    let operation = b.external_operation(a.operation_id).unwrap();
    assert_eq!(operation.effect_status, EffectStatus::Unknown);
    let attempt = b.external_operation_attempt(a.operation_id).unwrap();
    assert_eq!(attempt.attempt_id, a.attempt_id);
    assert_eq!(attempt.dispatch_stage, AttemptDispatchStage::Armed);

    // The verified closure arrived with the facts.
    assert_eq!(
        b.cas.read_object(&a.home.digest).unwrap(),
        b"home manifest bytes"
    );
    assert_eq!(
        b.cas.read_object(&a.checkpoint.digest).unwrap(),
        b"checkpoint body"
    );
    assert_eq!(
        std::fs::read_to_string(b_memory.join("note.md")).unwrap(),
        "memory body"
    );

    // Imported work is parked here: a replica is not a second live writer.
    let task = b.external_task(a.task_id).unwrap();
    assert!(matches!(task.state, TaskState::Pending { .. }));
    assert!(matches!(
        task.dispatch_eligibility,
        DispatchEligibility::Parked { .. }
    ));
}

#[test]
fn debt_needs_a_verified_closure_and_a_replay_duplicates_nothing() {
    let a = seeded_store();
    let peer = EntityId::new();
    let options = CognitionSnapshotOptions::default();
    let mut archive: Vec<u8> = Vec::new();
    let receipt = a
        .store
        .write_cognition_archive(&options, Some(peer), &mut archive)
        .unwrap();
    assert!(receipt.complete);

    let status = a.store.cognition_peer_status(peer, &options).unwrap();
    assert!(
        !status.verified_recoverable,
        "an unacknowledged export is not recoverable at the peer"
    );
    assert!(!status.unsent_changes, "the export carries the current snapshot");
    assert!(status.unverified_transfer);

    // A partial transfer never advances the acknowledgement.
    a.store
        .record_cognition_ack(&CognitionAck {
            peer_id: peer,
            fingerprint: receipt.fingerprint.clone(),
            high_water: receipt.high_water,
            verified: false,
            missing: vec![Digest::blake3(b"not delivered")],
            note: Some("transfer stopped".into()),
        })
        .unwrap();
    let status = a.store.cognition_peer_status(peer, &options).unwrap();
    assert!(!status.verified_recoverable);
    assert!(status.last_failure.is_some());

    // A new local fact is debt until the peer verified a newer snapshot.
    a.store
        .insert_memory_entry(&MemoryEntry::new(a.agent_id, "written while offline"))
        .unwrap();
    // The source also continues the same task: that is a continuation, not a
    // divergence.
    let mut advanced = a.store.external_task(a.task_id).unwrap();
    advanced.record_revision = advanced.record_revision.next();
    advanced
        .memos
        .insert("source_continued".into(), serde_json::json!("newer"));
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(advanced);
    a.store.commit(batch).unwrap();
    let status = a.store.cognition_peer_status(peer, &options).unwrap();
    assert!(
        status.unsent_changes,
        "the offline fact is not protected at the peer"
    );
    assert!(!status.verified_recoverable);

    let b_dir = tmp_dir();
    let b = Store::open(b_dir.join("b.db"), b_dir.join("cas")).unwrap();

    // A truncated transfer is refused and publishes nothing.
    let mut broken = archive.clone();
    broken.truncate(broken.len() - 12);
    assert!(
        b.import_cognition_archive(&broken[..], &CognitionImportOptions::default())
            .is_err(),
        "a truncated transfer must not be published"
    );
    assert!(
        b.session_events_range(a.session_id, 0, i64::MAX)
            .unwrap()
            .is_empty(),
        "the refused transfer left no fact behind"
    );

    // The complete transfer arrives and is verified.
    let outcome = b
        .import_cognition_archive(&archive[..], &CognitionImportOptions::default())
        .unwrap();
    assert!(outcome.inserted > 0);
    let ack = outcome.ack(peer);
    assert!(ack.verified);
    a.store.record_cognition_ack(&ack).unwrap();
    let status = a.store.cognition_peer_status(peer, &options).unwrap();
    assert!(!status.verified_recoverable, "the peer still holds an older snapshot");
    assert!(status.unsent_changes);

    // The peer receives the newer snapshot and verifies it.
    let mut newer: Vec<u8> = Vec::new();
    let newer_receipt = a
        .store
        .write_cognition_archive(&options, Some(peer), &mut newer)
        .unwrap();
    assert!(newer_receipt.complete);
    let outcome = b
        .import_cognition_archive(&newer[..], &CognitionImportOptions::default())
        .unwrap();
    assert!(outcome.inserted > 0, "the offline fact arrived");
    assert!(
        outcome.updated > 0,
        "the continued task must advance, not look like a divergence"
    );
    assert!(
        outcome.conflicts.is_empty(),
        "a continuing source is not a divergence: {:?}",
        outcome.conflicts
    );
    a.store.record_cognition_ack(&outcome.ack(peer)).unwrap();
    let status = a.store.cognition_peer_status(peer, &options).unwrap();
    assert!(status.verified_recoverable, "the peer holds the same snapshot");
    assert!(!status.unsent_changes);
    assert!(!status.unverified_transfer);

    // A replay of the same snapshot duplicates nothing.
    let replay = b
        .import_cognition_archive(&newer[..], &CognitionImportOptions::default())
        .unwrap();
    assert_eq!(replay.inserted, 0, "a replay inserted a duplicate fact");
    assert!(replay.unchanged > 0);
    assert!(replay.conflicts.is_empty());
    assert_eq!(
        b.session_events_range(a.session_id, 0, i64::MAX)
            .unwrap()
            .len(),
        1,
        "a replay duplicated the raw history"
    );
}

#[test]
fn divergence_is_kept_and_the_workspace_is_not_recovery_data() {
    if git_available() {
        // The child owns its Git environment; parallel tests and the developer's
        // Git configuration are not changed.
        const TEMPLATE_CHILD: &str = "SHENKO_STORE_GIT_TEMPLATE_FIXTURE";
        if std::env::var_os(TEMPLATE_CHILD).is_none() {
            let fixture = tmp_dir();
            let template = fixture.join("template");
            std::fs::create_dir_all(template.join("hooks")).unwrap();
            std::fs::write(template.join("hooks/pre-commit"), b"#!/bin/sh\nexit 71\n").unwrap();
            std::fs::write(template.join("hooks/post-update.sample"), b"#!/bin/sh\nexit 72\n").unwrap();
            std::fs::write(template.join("template-extra"), b"ambient template bytes\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for name in ["pre-commit", "post-update.sample"] {
                    std::fs::set_permissions(template.join("hooks").join(name),
                        std::fs::Permissions::from_mode(0o770)).unwrap();
                }
            }
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "divergence_is_kept_and_the_workspace_is_not_recovery_data", "--nocapture"])
                .env(TEMPLATE_CHILD, &fixture)
                .env("GIT_TEMPLATE_DIR", &template)
                .status().unwrap();
            assert!(status.success(), "isolated Git template fixture failed");
            return;
        }
        let template_fixture = std::path::PathBuf::from(std::env::var_os(TEMPLATE_CHILD).unwrap());
        let control = template_fixture.join("ordinary-git-control");
        std::fs::create_dir(&control).unwrap();
        let status = std::process::Command::new("git").arg("-C").arg(&control)
            .args(["init", "--quiet", "--initial-branch=main"]).status().unwrap();
        assert!(status.success());
        // Prove that this inherited template would be copied without the explicit
        // managed-repository option; never execute its injected active hook.
        for relative in ["hooks/pre-commit", "hooks/post-update.sample", "template-extra"] {
            assert_eq!(std::fs::read(control.join(".git").join(relative)).unwrap(),
                std::fs::read(template_fixture.join("template").join(relative)).unwrap());
        }
    }
    let a = seeded_store();
    let memory = tmp_dir();
    std::fs::write(memory.join("note.md"), "memory body").unwrap();
    let workspace = tmp_dir();
    std::fs::write(workspace.join("scratch.txt"), "workspace body").unwrap();

    // The working directory is not recovery data unless it is asked for.
    let plain = a
        .store
        .export_cognition(&CognitionSnapshotOptions::default())
        .unwrap();
    assert!(
        plain.manifest.files.is_empty(),
        "the workspace must not travel by default"
    );
    let with_memory = a
        .store
        .export_cognition(&CognitionSnapshotOptions {
            memory_root: Some(memory.clone()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(with_memory.manifest.files.len(), 1);
    assert_eq!(with_memory.manifest.files[0].path, "note.md");
    let with_workspace = a
        .store
        .export_cognition(&CognitionSnapshotOptions {
            workspace_roots: vec![workspace.clone()],
            ..Default::default()
        })
        .unwrap();
    assert_eq!(with_workspace.manifest.files.len(), 1);
    assert_eq!(
        with_workspace.manifest.files[0].origin,
        shenko_store::cognition_archive::CognitionFileOrigin::Workspace
    );

    let mut archive: Vec<u8> = Vec::new();
    a.store
        .write_cognition_archive(&CognitionSnapshotOptions::default(), None, &mut archive)
        .unwrap();

    let b_dir = tmp_dir();
    let b = Store::open(b_dir.join("b.db"), b_dir.join("cas")).unwrap();
    b.import_cognition_archive(&archive[..], &CognitionImportOptions::default())
        .unwrap();

    // The receiving store continues the same task in its own way.
    let mut local = b.external_task(a.task_id).unwrap();
    local.record_revision = local.record_revision.next();
    local
        .memos
        .insert("local_edit".into(), serde_json::json!("kept here"));
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(local);
    b.commit(batch).unwrap();

    let outcome = b
        .import_cognition_archive(&archive[..], &CognitionImportOptions::default())
        .unwrap();
    // A task and its execution facts form ONE conflict unit: the local edit to
    // the task rejects the complete closure rather than grafting the remote
    // operations/attempts/evidence onto a diverged local task.
    let conflict_tables: Vec<&str> = outcome.conflicts.iter().map(|c| c.table.as_str()).collect();
    assert_eq!(
        conflict_tables,
        vec!["tasks", "operations", "attempts", "evidence_receipts"],
        "the divergence must reject the complete task closure"
    );
    let kept = b.external_task(a.task_id).unwrap();
    assert!(
        kept.memos.contains_key("local_edit"),
        "the local value must be kept"
    );
    let conflicts = b.cognition_conflicts(10).unwrap();
    assert_eq!(conflicts.len(), 4);

    // The memory history travels with the content, and the repository's own
    // configuration never leaves the node.
    if git_available() {
        let git_memory = tmp_dir();
        // This source repository is fixture input, not the receiver under test.
        assert!(git(&git_memory, &["init", "--quiet", "--template=", "--initial-branch=main"]).is_some());
        std::fs::write(git_memory.join("note.md"), "memory body").unwrap();
        assert!(git(&git_memory, &["add", "."]).is_some());
        assert!(
            git(
                &git_memory,
                &[
                    "-c",
                    "user.name=Shenko",
                    "-c",
                    "user.email=shenko@example.invalid",
                    "commit",
                    "--quiet",
                    "-m",
                    "memory",
                ]
            )
            .is_some()
        );
        let git_options = CognitionSnapshotOptions {
            memory_root: Some(git_memory.clone()),
            ..Default::default()
        };
        let export = a.store.export_cognition(&git_options).unwrap();
        assert!(
            export.manifest.git_history.is_some(),
            "the memory history must travel with the content"
        );
        let mut git_archive: Vec<u8> = Vec::new();
        a.store
            .write_cognition_archive(&git_options, None, &mut git_archive)
            .unwrap();
        let b_memory = tmp_dir();
        let outcome = b
            .import_cognition_archive(
                &git_archive[..],
                &CognitionImportOptions {
                    memory_root: Some(b_memory.clone()),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(outcome.restored_git_history);
        // The restored metadata lives beside the writable memory directory.
        let b_metadata = shenko_store::memory_git_dir(&b_memory);
        for relative in ["hooks/pre-commit", "hooks/post-update.sample", "template-extra"] {
            assert!(!b_metadata.join(relative).exists(),
                "restored managed Git inherited an ambient template: {relative}");
        }
        assert_eq!(
            std::fs::read_to_string(b_memory.join("note.md")).unwrap(),
            "memory body"
        );
        let restored_head = git_at(&b_metadata, &b_memory, &["rev-parse", "HEAD"]);
        assert_eq!(
            restored_head.as_deref().map(str::trim),
            git(&git_memory, &["rev-parse", "HEAD"]).as_deref().map(str::trim),
            "the restored history must reach the same commit"
        );
        let retained_hook = b_metadata.join("hooks/pre-commit");
        std::fs::create_dir_all(retained_hook.parent().unwrap()).unwrap();
        std::fs::write(&retained_hook, b"#!/bin/sh\n# retained receiver hook\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&retained_hook, std::fs::Permissions::from_mode(0o750)).unwrap();
        }
        let hook_bytes = std::fs::read(&retained_hook).unwrap();
        let config_bytes = std::fs::read(b_metadata.join("config")).unwrap();
        let original_head =
            git_at(&b_metadata, &b_memory, &["rev-parse", "HEAD"]).unwrap();
        #[cfg(unix)]
        let hook_mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&retained_hook).unwrap().permissions().mode()
        };
        let repeated = b.import_cognition_archive(
            &git_archive[..],
            &CognitionImportOptions {
                memory_root: Some(b_memory.clone()),
                ..Default::default()
            },
        ).unwrap();
        assert!(repeated.restored_git_history);
        assert_eq!(
            git_at(&b_metadata, &b_memory, &["rev-parse", "HEAD"]).unwrap(),
            original_head
        );
        assert_eq!(std::fs::read(&retained_hook).unwrap(), hook_bytes);
        assert_eq!(std::fs::read(b_metadata.join("config")).unwrap(), config_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&retained_hook).unwrap().permissions().mode(), hook_mode);
        }
    }
}

/// Run one Git command against an explicit metadata directory.
fn git_at(metadata: &std::path::Path, work_tree: &std::path::Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(metadata)
        .arg("--work-tree")
        .arg(work_tree)
        .args(args)
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        None
    }
}

fn git_available() -> bool {
    std::process::Command::new("git")
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()?;
    if output.status.success() {
        Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
    } else {
        None
    }
}

/// A preserved deleted file is a filesystem fact, not a row: the retirement
/// root is reserved and registered BEFORE any byte moves, so a later import
/// failure (here the workspace restoration) can never leave the preserved
/// bytes unregistered under the managed memory root.
#[test]
fn file_retirement_reservation_survives_a_rolled_back_import() {
    let dir = tmp_dir();
    let source = Store::open(dir.join("source.db"), dir.join("source-cas")).unwrap();
    let source_memory = dir.join("source-memory");
    let source_workspace = dir.join("source-workspace");
    std::fs::create_dir_all(&source_memory).unwrap();
    std::fs::create_dir_all(&source_workspace).unwrap();
    std::fs::write(source_memory.join("keep.md"), b"kept").unwrap();
    std::fs::write(source_memory.join("gone.md"), b"the retired body").unwrap();
    std::fs::write(source_workspace.join("draft.md"), b"first draft").unwrap();
    let source_options = || CognitionSnapshotOptions {
        memory_root: Some(source_memory.clone()),
        workspace_roots: vec![source_workspace.clone()],
        include_git_history: false,
        ..Default::default()
    };
    let mut first = Vec::new();
    source.write_cognition_archive(&source_options(), None, &mut first).unwrap();
    let receiver_dir = dir.join("receiver");
    let receiver_memory = receiver_dir.join("memory");
    let receiver_workspace = receiver_dir.join("workspace");
    std::fs::create_dir_all(&receiver_memory).unwrap();
    std::fs::create_dir_all(&receiver_workspace).unwrap();
    let peer = EntityId::new();
    let receiver_options = || CognitionImportOptions {
        memory_root: Some(receiver_memory.clone()),
        workspace_root: Some(receiver_workspace.clone()),
        peer_id: Some(peer),
        ..Default::default()
    };
    let receiver = Store::open(receiver_dir.join("store.db"), receiver_dir.join("cas")).unwrap();
    assert!(receiver.import_cognition_archive(&first[..], &receiver_options()).unwrap()
        .ack(EntityId::new()).verified);
    assert_eq!(std::fs::read_to_string(receiver_memory.join("gone.md")).unwrap(), "the retired body");
    // The source deletes one memory file and adds a new workspace file. The
    // receiver's workspace holds a regular file where that directory must be,
    // so the workspace restoration fails AFTER the memory file was preserved.
    std::fs::remove_file(source_memory.join("gone.md")).unwrap();
    std::fs::create_dir_all(source_workspace.join("blocked")).unwrap();
    std::fs::write(source_workspace.join("blocked/new.md"), b"a new file").unwrap();
    std::fs::write(receiver_workspace.join("blocked"), b"a local file where a directory is needed").unwrap();
    let mut second = Vec::new();
    source.write_cognition_archive(&source_options(), None, &mut second).unwrap();
    drop(receiver);
    let receiver = Store::open(receiver_dir.join("store.db"), receiver_dir.join("cas")).unwrap();
    assert!(receiver.import_cognition_archive(&second[..], &receiver_options()).is_err(),
        "the workspace restoration failure must refuse the import");
    // The rename really happened: the bytes are preserved, not deleted.
    assert!(!receiver_memory.join("gone.md").exists(), "the deleted path was preserved, not left in place");
    let conn = rusqlite::Connection::open(receiver_dir.join("store.db")).unwrap();
    let roots: Vec<String> = conn.prepare("SELECT path FROM cognition_retirements").unwrap()
        .query_map([], |row| row.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
    assert_eq!(roots.len(), 1, "the reservation survived the rolled-back import: {roots:?}");
    let mut preserved = Vec::new();
    let mut pending = vec![PathBuf::from(&roots[0])];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() && entry.file_name() == "gone.md" {
                preserved.push(std::fs::read_to_string(entry.path()).unwrap());
            }
        }
    }
    assert_eq!(preserved, vec!["the retired body".to_string()]);
    // The rolled-back facts left no tombstone, and the registered root is not
    // re-exported as live memory content.
    let tombstone: Option<String> = conn.query_row(
        "SELECT state FROM cognition_file_baselines WHERE peer_id=?1 AND origin='memory' AND path='gone.md'",
        [peer.to_string()], |row| row.get(0)).ok();
    assert_eq!(tombstone.as_deref(), Some("present"), "the refused import advanced no file baseline");
    drop(conn);
    let receiver = Store::open(receiver_dir.join("store.db"), receiver_dir.join("cas")).unwrap();
    let export = receiver.export_cognition(&CognitionSnapshotOptions {
        memory_root: Some(receiver_memory.clone()),
        include_git_history: false,
        ..Default::default()
    }).unwrap();
    assert!(export.manifest.files.iter().all(|file| !file.path.contains(".shenko-retired")),
        "{:?}", export.manifest.files.iter().map(|file| &file.path).collect::<Vec<_>>());
}

#[test]
fn refused_evidence_keeps_both_bound_task_units_atomic() -> anyhow::Result<()> {
    let source = seeded_store();
    let mut task = source.store.external_task(source.task_id)?;
    task.task_id = EntityId::new();
    let second_task = task.task_id;
    let mut operation = source.store.external_operation(source.operation_id)?;
    operation.operation_id = EntityId::new();
    operation.task_id = second_task;
    operation.logical_key = "second-refused-event".into();
    let second_operation = operation.operation_id;
    let mut attempt = source.store.external_attempt(source.attempt_id)?;
    attempt.attempt_id = EntityId::new();
    attempt.operation_id = second_operation;
    attempt.invocation_id = EntityId::new();
    let second_attempt = attempt.attempt_id;
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task);
    batch.operation_upserts.push(operation);
    batch.attempt_upserts.push(attempt);
    source.store.commit(batch)?;

    let mut original = source.store.external_operation_evidence(source.operation_id)?.remove(0);
    original.receipt_id = EntityId::new();
    original.source_id = "root-linked-recovery".into();
    original.source_event_key = Some("original".into());
    let mut batch = WriteBatch::new();
    batch.evidence_upserts.push(original.clone());
    source.store.commit(batch)?;
    let mut refused = original;
    refused.receipt_id = EntityId::new();
    refused.operation_id = Some(second_operation);
    refused.attempt_id = Some(second_attempt);
    refused.raw_ref = source.store.cas.seal_object(
        b"different original reported under the same source event key",
        "text/plain", "evidence", "raw", 1,
    )?.object;
    let mut batch = WriteBatch::new();
    batch.evidence_upserts.push(refused);
    let refusal = source.store.commit(batch).expect_err("a different original must conflict");
    assert!(matches!(&refusal, shenko_types::error::ShenkoError::Protocol(error) if error.code == "RECEIPT_KEY_CONFLICT"), "{refusal}");
    let refused = source.store.external_receipt_conflicts(second_operation)?.remove(0);

    let root = tmp_dir();
    let db = root.join("receiver.db");
    let cas = root.join("cas");
    let receiver = Store::open(db.clone(), cas.clone())?;
    let peer = EntityId::new();
    let options = CognitionImportOptions { peer_id: Some(peer), ..Default::default() };
    let export = |store: &Store| -> anyhow::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        assert!(store.write_cognition_archive(&Default::default(), None, &mut bytes)?.complete);
        Ok(bytes)
    };
    let first = export(&source.store)?;
    assert!(receiver.import_cognition_archive(&first[..], &options)?.ack(peer).verified);
    let ids = [source.task_id, second_task];
    let before = ids.map(|id| receiver.external_task(id).unwrap());
    let mut batch = WriteBatch::new();
    for id in ids {
        let mut task = source.store.external_task(id)?;
        task.record_revision = task.record_revision.next();
        task.memos.insert("continued".into(), true.into());
        batch.task_upserts.push(task);
    }
    source.store.commit(batch)?;
    let source_db = rusqlite::Connection::open(&source.db_path)?;
    source_db.execute("UPDATE evidence_receipt_conflicts SET data=json_set(data,'$.receipt.producer_epoch',99) WHERE conflict_id=?1",
        [refused.conflict_id.to_string()])?;
    let changed = export(&source.store)?;
    let outcome = receiver.import_cognition_archive(&changed[..], &options)?;
    assert!(!outcome.ack(peer).verified);
    assert!(ids.iter().all(|id| outcome.conflicts.iter().any(|c| c.table == "tasks" && c.key == id.to_string())));
    drop(receiver);
    let reopened = Store::open(db, cas)?;
    for (id, expected) in ids.into_iter().zip(before) {
        assert_eq!(serde_json::to_value(reopened.external_task(id)?)?, serde_json::to_value(expected)?);
    }
    assert_eq!(serde_json::to_value(reopened.external_receipt_conflicts(second_operation)?)?, serde_json::json!([refused]));
    Ok(())
}

/// The replication pass asks for this fingerprint on every tick. It may reuse
/// the last value only while nothing it covers changed, and it always equals
/// the fingerprint of a full export of the same state.
#[test]
fn fingerprint_follows_every_covered_change() {
    let dir = tmp_dir();
    let db = dir.join("a.db");
    let store = Store::open(db.clone(), dir.join("cas")).unwrap();
    let memory = dir.join("memory");
    std::fs::create_dir_all(&memory).unwrap();
    std::fs::write(memory.join("note.md"), b"first").unwrap();
    let options = CognitionSnapshotOptions { memory_root: Some(memory.clone()), ..Default::default() };
    let mut seen: Vec<Digest> = Vec::new();
    let mut check = |label: &str| {
        let (fingerprint, _) = store.cognition_fingerprint(&options).unwrap();
        assert_eq!(store.cognition_fingerprint(&options).unwrap().0, fingerprint, "{label}: stable");
        assert_eq!(store.export_cognition(&options).unwrap().manifest.fingerprint, fingerprint, "{label}");
        assert!(!seen.contains(&fingerprint), "{label} must change the fingerprint");
        seen.push(fingerprint);
    };
    check("initial state");
    std::fs::write(memory.join("note.md"), b"second").unwrap();
    check("a memory file");
    store.insert_memory_entry(&MemoryEntry::new(EntityId::new(), "written by this handle")).unwrap();
    check("a row written by this handle");
    legacy_pending(&db, EntityId::new(), "save", "written by another connection");
    check("a row written by another connection");
    if git_available() {
        assert!(git(&memory, &["init", "--quiet", "-b", "main"]).is_some());
        assert!(git(&memory, &["add", "-A"]).is_some());
        let commit = ["-c", "user.name=Shenko", "-c", "user.email=shenko@example.invalid",
            "commit", "--quiet"];
        assert!(git(&memory, &[&commit[..], &["-m", "first"]].concat()).is_some());
        check("a Git commit");
        assert!(git(&memory, &[&commit[..], &["--allow-empty", "-m", "second"]].concat()).is_some());
        check("a Git commit that changes no file");
    }
}
