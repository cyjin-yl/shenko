//! Cancellation and budget behavior of the gated closure traversal.
//!
//! Closure reads do not write CAS. Export order is reserved before those
//! reads and is never reused, even if no receipt can be produced.
use std::collections::BTreeSet;
use std::fs;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use anyhow::Result;
use shenko_types::ids::EntityId;
use shenko_types::object::{Digest, ObjectRef};
use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};
use crate::roots::{CasWriteFence, ClosureGate};
use crate::store::Store;

fn fixture(name: &str) -> Result<Store> {
    let root = std::env::temp_dir().join(format!("shenko-closure-gate-{name}-{}", EntityId::new()));
    fs::create_dir(&root)?;
    Store::open(root.join("store.db"), root.join("cas"))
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
    // Interrupt a single object during its read, before the queue advances.
    let checks = AtomicUsize::new(0);
    let cancel = || checks.fetch_add(1, Ordering::SeqCst) >= 2;
    let firing = ClosureGate::new(Some(&cancel as &dyn Fn() -> bool), None);
    let error = store.collect_closure_gated(&roots[..1], Some(&firing)).unwrap_err();
    assert!(error.to_string().contains("cancelled"), "{error:#}");

    // A gate that never fires returns the identical result through the
    // gated path, so the gate itself cannot change the outcome.
    let never_fires = || false;
    let never = ClosureGate::new(Some(&never_fires as &dyn Fn() -> bool), None);
    let (gated, gated_missing) = store.collect_closure_gated(&roots, Some(&never))?;
    assert!(gated_missing.is_empty());
    assert_eq!(gated.len(), 3);

    // The ungated pass completes with the same object set after a stop.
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
    let order = || store.ledger.conn.lock().query_row(
        "SELECT COALESCE(MAX(sequence),0) FROM cognition_export_order", [], |row| row.get::<_, u64>(0),
    );
    let before = order()?;
    let high_water = store.current_commit_seq()?;
    // Cancel only after the consistent snapshot's reservation commits.
    let committed = || store.ledger.conn.try_lock().is_some_and(|conn| {
        conn.query_row("SELECT COALESCE(MAX(sequence),0) FROM cognition_export_order", [],
            |row| row.get::<_, u64>(0)).unwrap() > before
    });
    let fired = ClosureGate::new(Some(&committed), None);
    let error = store
        .export_cognition_with_gate(&Default::default(), Some(&fired))
        .err()
        .expect("gated export should stop");
    assert!(error.to_string().contains("cancelled"), "{error:#}");
    assert_eq!(order()?, before + 1);
    drop(CasWriteFence::acquire(store.cas.base(), 0)?);
    let expired = ClosureGate::new(None, Some(Duration::ZERO));
    let error = store
        .cognition_fingerprint_with_gate(&Default::default(), Some(&expired))
        .unwrap_err();
    assert!(error.to_string().contains("budget"), "{error:#}");
    assert!(store.cognition_fingerprint_memo.lock().is_empty());
    assert_eq!(order()?, before + 1);
    assert_eq!(store.current_commit_seq()?, high_water);
    drop(CasWriteFence::acquire(store.cas.base(), 0)?);
    for root in &roots { store.cas.verified_object_path(root)?; }

    // A partial archive has neither a completed transfer nor an ACK.
    let (fingerprint, _) = store.cognition_fingerprint(&Default::default())?;
    let mut prefix = [0; 32];
    assert!(store.write_cognition_archive(&Default::default(), Some(EntityId::new()), &mut prefix[..]).is_err());
    assert_ne!(prefix, [0; 32]);
    assert_eq!(order()?, before + 2);
    drop(CasWriteFence::acquire(store.cas.base(), 0)?);
    assert_eq!(store.ledger.conn.lock().query_row("SELECT COUNT(*) FROM cognition_peers", [],
        |row| row.get::<_, u64>(0))?, 0);
    let again = store.export_cognition(&Default::default())?;
    assert!(again.manifest.blocking_gaps().is_empty());
    assert_eq!(again.manifest.source_snapshot_seq, before + 3);
    assert_eq!(fingerprint, again.manifest.fingerprint);
    assert!(again.write_archive(std::io::sink())?.complete);
    // Even a warm memo cannot bypass cancellation.
    let never = ClosureGate::new(None, None);
    let (gated_fingerprint, _) =
        store.cognition_fingerprint_with_gate(&Default::default(), Some(&never))?;
    let (plain_fingerprint, _) = store.cognition_fingerprint(&Default::default())?;
    assert_eq!(gated_fingerprint, plain_fingerprint);
    assert_eq!(gated_fingerprint, fingerprint);
    assert!(store.cognition_fingerprint_with_gate(&Default::default(), Some(&fired)).is_err());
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
    let child = store.cas.seal_object(b"seed", "application/json", "test", "json", 1)?.object;
    let mut bytes = serde_json::to_vec(&serde_json::json!({"objects": [child]}))?;
    let parent = store.cas.seal_object(&bytes, "application/json", "test", "json", 1)?.object;
    let (objects, missing) = store.collect_closure(std::slice::from_ref(&parent))?;
    assert!(missing.is_empty());
    assert!(objects.iter().any(|entry| entry.digest == child.digest));

    // A complete reference followed by junk rolls back discovery. Verify
    // the unparsed suffix beyond read-ahead, including same-size corruption.
    bytes.extend_from_slice(b"!invalid");
    bytes.resize(160 * 1024, b'x');
    let history = store.cas.seal_object(&bytes, "application/json", "test", "json", 1)?.object;
    let (objects, missing) = store.collect_closure(std::slice::from_ref(&history))?;
    assert!(missing.is_empty());
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].digest, history.digest);
    *bytes.last_mut().unwrap() = b'y';
    fs::write(store.cas.verified_object_path(&history)?, bytes)?;
    fs::write(store.cas.verified_object_path(&child)?, b"{}")?;
    let (_, missing) = store.collect_closure(&[parent, history.clone()])?;
    assert!(missing.contains(&history.digest) && missing.contains(&child.digest));
    Ok(())
}

#[test]
fn repeated_closure_reads_and_checks_every_object_again() -> Result<()> {
    let store = fixture("repeated")?;
    let child = store.cas.seal_object(b"{\"n\":1}", "application/json", "test", "json", 1)?.object;
    let hint = store.cas.seal_object(b"optional", "text/plain", "test", "raw", 1)?.object;
    let invalid = ObjectRef { digest: Digest("blake3:short".into()), ..child.clone() };
    let bytes = serde_json::to_vec(&serde_json::json!({"objects": [child, child], "checksum": hint.digest}))?;
    let parent = store.cas.seal_object(&bytes, "application/json", "test", "json", 1)?.object;
    let roots = std::slice::from_ref(&parent);
    let walk = || -> Result<_> {
        let before = store.cas.payload_read_bytes();
        let (objects, missing) = store.collect_closure(roots)?;
        Ok((objects, missing, store.cas.payload_read_bytes() - before))
    };
    let first = walk()?;
    assert_eq!((first.0.len(), first.1.len(), first.2), (3, 0, parent.bytes + child.bytes + hint.bytes));
    // The second walk knows the references and still reads every byte.
    assert_eq!(walk()?, first);
    assert_eq!(store.missing_from_closure(&[parent.clone(), invalid.clone()]), BTreeSet::from([invalid.digest]));
    fs::remove_file(store.cas.verified_object_path(&child)?)?;
    assert_eq!(walk()?.1, vec![child.digest.clone()]);
    let mut damaged = bytes.clone();
    damaged[0] = b'[';
    fs::write(store.cas.verified_object_path(&parent)?, damaged)?;
    assert_eq!(walk()?.1, vec![parent.digest.clone()]);
    Ok(())
}
