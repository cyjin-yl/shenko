//! Cancellation and budget behavior of the gated closure traversal.
//!
//! The gate is checked only between objects, so a cancelled pass leaves
//! exactly the read-only state a completed pass would have produced: CAS
//! objects were sealed before the pass started, the traversal itself
//! writes nothing. These tests pin that contract plus the wall-clock
//! budget, which must stop deterministically without any fixed sleep.
use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use anyhow::Result;
use shenko_types::ids::EntityId;
use shenko_types::object::ObjectRef;
use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};
use crate::roots::ClosureGate;
use crate::store::Store;

fn fixture(name: &str) -> Result<Store> {
    let root = std::env::temp_dir().join(format!("shenko-closure-gate-{name}-{}", EntityId::new()));
    fs::create_dir(&root)?;
    Ok(Store::open(root.join("store.db"), root.join("cas"))?)
}

fn seal_seeds(store: &Store, count: usize) -> Result<Vec<ObjectRef>> {
    (0..count)
        .map(|index| {
            let bytes = format!("{{\"seed\":{index},\"padding\":\"{}\"}}", "x".repeat(64))
                .into_bytes();
            Ok(store
                .cas
                .seal_object(&bytes, "application/json", "test", "json", 1)?
                .object)
        })
        .collect()
}

fn commit_session(store: &Store, roots: &[ObjectRef]) -> Result<()> {
    let session_id = EntityId::new();
    let mut batch = WriteBatch::new();
    batch.raw_session_upserts.push(RawSession {
        session_id,
        agent_id: EntityId::new(),
        started_at: "2026-12-12T00:00:00Z".into(),
        data: "{}".into(),
    });
    batch.session_event_upserts.push(RawSessionEvent {
        event_id: EntityId::new(),
        session_id,
        seq: 1,
        event_type: "message".into(),
        role: "user".into(),
        data: serde_json::json!({"objects": roots, "seed": "closure-gate"}).to_string(),
    });
    store.commit(batch)?;
    Ok(())
}

#[test]
fn gated_closure_cancels_between_objects_without_dirty_state() -> Result<()> {
    let store = fixture("cancel")?;
    let roots = seal_seeds(&store, 3)?;
    // Three roots produce exactly three gate checks (one per queue pop);
    // the predicate fires on the third, so roots one and two are verified.
    let checks = AtomicUsize::new(0);
    let cancel = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
    let firing = ClosureGate::new(Some(&cancel as &dyn Fn() -> bool), None);
    let error = store.collect_closure_gated(&roots, Some(&firing)).unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error:#}");

    // A gate that never fires returns the identical result through the
    // gated path, so the gate itself cannot change the outcome.
    let never_fires = || false;
    let never = ClosureGate::new(Some(&never_fires as &dyn Fn() -> bool), None);
    let (gated, gated_missing) = store.collect_closure_gated(&roots, Some(&never))?;
    assert!(gated_missing.is_empty());
    assert_eq!(gated.len(), 3);

    // The ungated pass (the replication writer's actual call) completes
    // after a cancelled pass with the same object set.
    let (plain, plain_missing) = store.collect_closure(&roots)?;
    assert!(plain_missing.is_empty());
    let gated_digests: BTreeSet<_> = gated.iter().map(|entry| entry.digest.clone()).collect();
    let plain_digests: BTreeSet<_> = plain.iter().map(|entry| entry.digest.clone()).collect();
    assert_eq!(gated_digests, plain_digests);
    for root in &roots {
        assert!(!store.cas.read_object(&root.digest)?.is_empty());
    }
    Ok(())
}

#[test]
fn gated_export_and_fingerprint_cancellation_leaves_next_pass_consistent() -> Result<()> {
    let store = fixture("export")?;
    let roots = seal_seeds(&store, 3)?;
    commit_session(&store, &roots)?;
    let always = || true;
    let fired = ClosureGate::new(Some(&always as &dyn Fn() -> bool), None);
    let error = store
        .export_cognition_with_gate(&Default::default(), Some(&fired))
        .err()
        .expect("gated export should stop");
    assert!(error.to_string().contains("cancelled"), "{error:#}");
    let error = store
        .cognition_fingerprint_with_gate(&Default::default(), Some(&fired))
        .unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error:#}");

    // The cancelled computations wrote nothing: the next plain export
    // succeeds, and two consecutive exports agree on the fingerprint.
    let export = store.export_cognition(&Default::default())?;
    assert!(export.manifest.blocking_gaps().is_empty());
    let again = store.export_cognition(&Default::default())?;
    assert_eq!(export.manifest.fingerprint, again.manifest.fingerprint);
    // The cancelled fingerprint did not poison the memo: a never-firing
    // gated fingerprint recomputes and matches the plain fingerprint.
    let never = ClosureGate::new(None, None);
    let (gated_fingerprint, _) =
        store.cognition_fingerprint_with_gate(&Default::default(), Some(&never))?;
    let (plain_fingerprint, _) = store.cognition_fingerprint(&Default::default())?;
    assert_eq!(gated_fingerprint, plain_fingerprint);
    Ok(())
}

#[test]
fn gated_closure_wall_clock_budget_stops_deterministically() -> Result<()> {
    let store = fixture("budget")?;
    let roots = seal_seeds(&store, 3)?;
    // A zero budget satisfies `elapsed() >= budget` at the very first
    // check, so the stop needs no timing at all.
    let exhausted = ClosureGate::new(None, Some(Duration::ZERO));
    let error = store.collect_closure_gated(&roots, Some(&exhausted)).unwrap_err();
    assert!(error.to_string().contains("budget"), "{error:#}");
    // A generous budget completes, and the same gate instance can be
    // reused for a second traversal (the budget is per-traversal).
    let generous = ClosureGate::new(None, Some(Duration::from_secs(60)));
    for _ in 0..2 {
        let (objects, missing) = store.collect_closure_gated(&roots, Some(&generous))?;
        assert!(missing.is_empty());
        assert_eq!(objects.len(), 3);
    }
    Ok(())
}

#[test]
fn closure_streams_nested_reference_discovery_and_length_check() -> Result<()> {
    let store = fixture("nested")?;
    let child = store
        .cas
        .seal_object(b"{\"child\":true}", "application/json", "test", "json", 1)?
        .object;
    let parent_bytes = serde_json::to_vec(&serde_json::json!({"objects": [child]}))?;
    let parent = store
        .cas
        .seal_object(&parent_bytes, "application/json", "test", "json", 1)?
        .object;
    // The streaming path must discover the nested reference exactly like
    // the DOM scanner did, without retaining the parent's full bytes.
    let (objects, missing) = store.collect_closure(&[parent.clone()])?;
    assert!(missing.is_empty(), "{missing:?}");
    let digests: BTreeSet<_> = objects.iter().map(|entry| entry.digest.clone()).collect();
    assert!(digests.contains(&parent.digest), "{digests:?}");
    assert!(digests.contains(&child.digest), "{digests:?}");
    // Truncating the child on disk makes it missing through the streaming
    // length check, never through an out-of-memory full read.
    let path = store.cas.verified_object_path(&child)?;
    fs::write(&path, b"{}")?;
    let (_, missing) = store.collect_closure(&[parent])?;
    assert!(missing.contains(&child.digest), "{missing:?}");
    Ok(())
}