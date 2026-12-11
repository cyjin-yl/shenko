//! Install write authority (issue #325): a retired generation must not start
//! new work, and must still accept the original attempt's late evidence.
//!
//! The installation permit decides this at the ledger boundary, so the case
//! uses a real Store, a real installation domain and the launcher pointer
//! published by the updater — no hand-written pointer file.

use std::fs;
use std::path::PathBuf;

use shenko_store::Store;
use shenko_store::subject_request::{
    SubjectRequestAttempt, SubjectRequestState, SubjectRequestTerminal,
};
use shenko_types::authority::is_authority_fenced;
use shenko_types::commit::CommitRef;
use shenko_types::error::{ErrorScope, ShenkoError};
use shenko_types::ids::{EntityId, LedgerSeq};
use shenko_types::object::{Digest, ObjectRef};
use shenko_update::{SLOT_DB_FILENAME, slots};

fn seal(store: &Store, value: &serde_json::Value) -> ObjectRef {
    store
        .cas
        .seal_object(
            &serde_json::to_vec(value).expect("value serializes"),
            "application/json",
            "retired-generation-authority",
            "json",
            1,
        )
        .expect("object seals")
        .object
}

fn attempt(store: &Store) -> SubjectRequestAttempt {
    SubjectRequestAttempt {
        schema_version: 1,
        request_id: EntityId::new(),
        attempt_id: EntityId::new(),
        agent_id: EntityId::new(),
        step_id: EntityId::new(),
        send_id: None,
        state: SubjectRequestState::Armed,
        input_plan_ref: seal(store, &serde_json::json!({ "kind": "frozen_input" })),
        payload_digest: Digest::blake3(b"retired-generation-authority/payload"),
        provider_binding_digest: Digest::blake3(b"retired-generation-authority/binding"),
        terminal: None,
        resolved_terminal: None,
        // The store assigns the real commit inside its own transaction.
        created_commit: CommitRef::new(store.ledger.ledger_id(), LedgerSeq(0)),
    }
}

fn installation(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "shenko-retired-authority-{tag}-{}",
        EntityId::new()
    ));
    fs::create_dir_all(root.join("versions").join("selected")).expect("slot roots exist");
    root
}

#[test]
fn a_retired_generation_refuses_new_dispatch_and_still_keeps_its_original_late_evidence() {
    let root = installation("refusal");
    let retired_db = root.join(SLOT_DB_FILENAME);
    let selected_dir = root.join("versions").join("selected");

    // Before any pointer exists the root database is the live slot, so the
    // original attempt arms there.
    let retired = Store::open(retired_db.clone(), root.join("cas")).expect("root store opens");
    let original = attempt(&retired);
    retired
        .arm_subject_request(&original)
        .expect("the live slot arms its own request");

    // The updater points the launcher at a new generation, which makes the
    // root database the retired one.
    {
        let _selected = Store::open(selected_dir.join(SLOT_DB_FILENAME), root.join("cas"))
            .expect("selected slot opens");
    }
    slots::publish_current_slot(&root, &selected_dir).expect("the pointer names the new slot");

    // New work from the retired generation is refused by the installation
    // permit, not by a missing table or a closed writer.
    let error = retired
        .arm_subject_request(&attempt(&retired))
        .expect_err("a retired generation armed new work");
    assert!(
        is_authority_fenced(&error),
        "the refusal is not an authority fence: {error:#}"
    );
    // The typed Display keeps the protocol code only; the original reason is
    // the structured detail the fence carries.
    let ShenkoError::Protocol(protocol) = &error else {
        panic!("the refusal is not a protocol fence: {error:#}");
    };
    assert_eq!(protocol.scope, ErrorScope::Writer);
    let reason = protocol.details["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("retired or unselected installation slot"),
        "the refusal does not name the retired slot: {reason}"
    );

    // The original attempt's late evidence is still admitted: a retired
    // generation keeps the facts of work it already owns.
    let result_ref = seal(&retired, &serde_json::json!({ "status": "success" }));
    let terminal = SubjectRequestTerminal {
        outcome: serde_json::json!({ "termination": { "kind": "provider_terminal" } }),
        result_ref: Some(result_ref.clone()),
        recorded_commit: CommitRef::new(retired.ledger.ledger_id(), LedgerSeq(0)),
    };
    retired
        .record_subject_request_terminal(original.request_id, &terminal)
        .expect("the retired generation kept its original attempt's late evidence");
    let retained = retired
        .subject_request_attempt(original.request_id)
        .expect("attempt reads")
        .expect("the original attempt survives");
    assert_eq!(retained.state, SubjectRequestState::Terminal);
    assert_eq!(
        retained
            .terminal
            .as_ref()
            .and_then(|t| t.result_ref.clone()),
        Some(result_ref),
        "the late evidence lost its sealed result"
    );
    drop(retired);

    // The selected generation is unaffected: the fence is about the retired
    // slot, not about the installation.
    let selected = Store::open(selected_dir.join(SLOT_DB_FILENAME), root.join("cas"))
        .expect("selected store reopens");
    selected
        .arm_subject_request(&attempt(&selected))
        .expect("the selected generation still arms new work");
    drop(selected);

    fs::remove_dir_all(&root).ok();
}

#[test]
fn the_live_slot_admits_new_work_before_any_pointer_exists() {
    // The positive control for the refusal above: the same installation, with
    // no launcher pointer, is its own live slot.
    let root = installation("control");
    let store = Store::open(root.join(SLOT_DB_FILENAME), root.join("cas")).expect("store opens");
    store
        .arm_subject_request(&attempt(&store))
        .expect("the live slot arms new work");
    drop(store);
    fs::remove_dir_all(&root).ok();
}
