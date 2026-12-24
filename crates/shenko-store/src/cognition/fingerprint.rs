//! Durable fingerprint memo for the recovery snapshot.
//!
//! The in-process memo dies with the Store. A rebuilt installation — a new
//! incarnation over the same database and CAS — would otherwise re-read the
//! whole object closure on its first replication pass. This module records
//! each verified fingerprint in the ledger itself, keyed by the option set
//! and a connection-independent change state, so an unchanged rebuild reuses
//! it without reading any CAS payload.
//!
//! The durable state deliberately avoids per-connection quantities such as
//! `PRAGMA data_version`: it is a trigger-maintained row counter (durable,
//! shared by every connection and incarnation), the commit high water, the
//! CAS structural stamp (root identity plus every object's name, length,
//! timestamps and inode, hashed without reading payload) and the covered
//! file-tree stamp. A component that cannot be compared exactly is a miss,
//! never a hit: an uncertain state recomputes.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};

use shenko_types::ids::LedgerSeq;
use shenko_types::object::Digest;

use crate::store::Store;

use super::rows::TABLES;
use super::CognitionSnapshotOptions;

/// Schema for the durable memo: a single trigger-maintained row counter and
/// one verified-fingerprint row per option set. Both are additive own
/// tables; no existing row is rewritten.
const STAMP_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS cognition_stamp_counter (
        singleton INTEGER PRIMARY KEY CHECK(singleton=1),
        value INTEGER NOT NULL DEFAULT 0
    );
    INSERT INTO cognition_stamp_counter(singleton, value) VALUES(1, 0)
        ON CONFLICT(singleton) DO NOTHING;
    CREATE TABLE IF NOT EXISTS cognition_fingerprint_memos (
        option_key TEXT PRIMARY KEY,
        row_counter INTEGER NOT NULL,
        high_water INTEGER NOT NULL,
        cas_stamp BLOB NOT NULL,
        files_stamp BLOB NOT NULL,
        fingerprint TEXT NOT NULL,
        computed_at TEXT NOT NULL
    );
";

/// Install the durable memo schema and its change triggers. Every replicated
/// table, the retirement table and the commit log advance the shared counter
/// on any INSERT/UPDATE/DELETE, so the counter is a durable, connection-
/// independent signal that covered row state changed. Idempotent: every open
/// re-runs it and `IF NOT EXISTS` keeps it cheap.
pub(crate) fn install_stamp_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(STAMP_SCHEMA)?;
    let mut tables: Vec<&str> = TABLES.iter().map(|spec| spec.name).collect();
    tables.push("cognition_retirements");
    tables.push("commit_lines");
    // Read by the fingerprint path but not replicated: a write that changes
    // only this table must still advance the counter.
    tables.push("context_window_derivatives");
    tables.sort_unstable();
    tables.dedup();
    for table in tables {
        for (suffix, event) in [("ai", "INSERT"), ("au", "UPDATE"), ("ad", "DELETE")] {
            conn.execute_batch(&format!(
                "CREATE TRIGGER IF NOT EXISTS cognition_stamp_counter_{table}_{suffix}
                 AFTER {event} ON {table}
                 BEGIN
                     UPDATE cognition_stamp_counter SET value = value + 1 WHERE singleton=1;
                 END;"
            ))?;
        }
    }
    Ok(())
}

/// Stable key for one option set. The version prefix invalidates every
/// stored fingerprint when the fingerprint algorithm changes.
pub(crate) fn options_key(options: &CognitionSnapshotOptions) -> String {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"shenko-cognition-durable-fingerprint/1\n");
    hasher.update(&[options.memory_root.is_some() as u8]);
    if let Some(root) = &options.memory_root {
        update_path(&mut hasher, root);
    }
    let mut roots: Vec<&Path> = options.workspace_roots.iter().map(|root| root.as_path()).collect();
    roots.sort_unstable();
    for root in roots {
        update_path(&mut hasher, root);
    }
    hasher.update(b"\0");
    hasher.update(&[options.include_git_history as u8, options.local_boundary_preserved as u8]);
    hasher.update(&options.historical_controller_epoch.unwrap_or_default().to_le_bytes());
    hasher.update(&options.historical_commit_seq.unwrap_or_default().to_le_bytes());
    hasher.finalize().to_hex().to_string()
}

fn update_path(hasher: &mut blake3::Hasher, path: &Path) {
    let bytes = path.as_os_str().as_encoded_bytes();
    hasher.update(&(bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

/// The connection-independent state one fingerprint verification covered.
/// Captured before the closure re-read so the recorded memo names exactly
/// the state the fingerprint was verified against: a commit that lands
/// between capture and re-read only makes the next pass recompute.
#[derive(Clone)]
pub(crate) struct DurableState {
    option_key: String,
    row_counter: i64,
    high_water: LedgerSeq,
    cas_stamp: Vec<u8>,
    files_stamp: Vec<u8>,
}

/// Capture the durable state and report the memo row that matches it. A hit
/// is a verified fingerprint: the closure was verified against exactly this
/// row, CAS and file state, and CAS objects are immutable by digest, so the
/// payload never needs re-reading.
pub(crate) fn check(
    store: &Store,
    options: &CognitionSnapshotOptions,
    files_stamp: &blake3::Hash,
) -> Result<(DurableState, Option<(Digest, LedgerSeq)>)> {
    let option_key = options_key(options);
    let state = if let Some(mut reader) = store.snapshot_reader()? {
        capture(store, files_stamp, &option_key, reader.as_mut().context("snapshot reader opened")?)?
    } else {
        let conn = store.ledger.conn.lock();
        capture(store, files_stamp, &option_key, &conn)?
    };
    let hit = if let Some(mut reader) = store.snapshot_reader()? {
        load_matching(&state, reader.as_mut().context("snapshot reader opened")?)?
    } else {
        let conn = store.ledger.conn.lock();
        load_matching(&state, &conn)?
    };
    Ok((state, hit))
}

fn capture(
    store: &Store,
    files_stamp: &blake3::Hash,
    option_key: &str,
    conn: &Connection,
) -> Result<DurableState> {
    let row_counter: i64 = conn
        .query_row("SELECT value FROM cognition_stamp_counter WHERE singleton=1", [], |row| row.get(0))
        .context("read the durable change counter")?;
    let high_water: i64 = conn
        .query_row("SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |row| row.get(0))
        .context("read the commit high water")?;
    Ok(DurableState {
        option_key: option_key.to_string(),
        row_counter,
        high_water: LedgerSeq(u64::try_from(high_water)?),
        cas_stamp: store.cas.structural_stamp()?.as_bytes().to_vec(),
        files_stamp: files_stamp.as_bytes().to_vec(),
    })
}

fn load_matching(state: &DurableState, conn: &Connection) -> Result<Option<(Digest, LedgerSeq)>> {
    let row = conn
        .query_row(
            "SELECT row_counter, high_water, cas_stamp, files_stamp, fingerprint
             FROM cognition_fingerprint_memos WHERE option_key=?1",
            [state.option_key.as_str()],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, Vec<u8>>(2)?, row.get::<_, Vec<u8>>(3)?, row.get::<_, String>(4)?)),
        )
        .optional()
        .context("read the durable fingerprint memo")?;
    let Some((row_counter, high_water, cas_stamp, files_stamp, fingerprint)) = row else {
        return Ok(None);
    };
    if row_counter != state.row_counter
        || high_water != state.high_water.0 as i64
        || cas_stamp != state.cas_stamp
        || files_stamp != state.files_stamp
    {
        return Ok(None);
    }
    let digest = Digest(fingerprint);
    if !digest.0.starts_with("blake3:") {
        return Ok(None);
    }
    Ok(Some((digest, state.high_water)))
}

/// Record the verified fingerprint for this option set. Best effort: the
/// caller only uses it to make the *next* pass cheaper, so a failed write is
/// reported and ignored — the next pass recomputes and records again.
pub(crate) fn record(
    store: &Store,
    state: &DurableState,
    fingerprint: &Digest,
    high_water: LedgerSeq,
) {
    // The shared writer connection is the single mutation line: every step,
    // probe and ack commit queues on it, and one non-blocking attempt almost
    // never won that queue under production load — the durable memo table
    // stayed empty across production runs. Never block the caller on it: a
    // contended record defers to a detached writer instead. A memo naming a
    // state that has since moved only makes the next pass recompute, so
    // deferring is always safe.
    let Some(conn) = store.ledger.conn.try_lock() else {
        defer_record(store, state, fingerprint, high_water);
        return;
    };
    if let Err(error) = write_memo(&conn, state, fingerprint, high_water) {
        tracing::warn!(%error, "durable fingerprint memo write failed; the next pass recomputes");
    }
}

/// How long a deferred memo write waits for the writer connection. Every
/// commit frees the connection between transactions, so the budget only
/// expires behind a writer stuck for half a minute — the case every other
/// commit already fails closed on.
const RECORD_WRITER_WAIT: Duration = Duration::from_secs(30);

/// Park a detached writer on the connection's wait queue with a bounded
/// budget. The queue frees between every commit, so under production load
/// the memo lands without the fingerprint pass ever waiting on the writer.
fn defer_record(store: &Store, state: &DurableState, fingerprint: &Digest, high_water: LedgerSeq) {
    let conn = std::sync::Arc::clone(&store.ledger.conn);
    let state = state.clone();
    let fingerprint = fingerprint.clone();
    if let Err(error) = std::thread::Builder::new()
        .name("shenko-fingerprint-memo".into())
        .spawn(move || {
            let written = conn
                .try_lock_for(RECORD_WRITER_WAIT)
                .context("durable fingerprint memo: writer connection stayed busy")
                .and_then(|conn| write_memo(&conn, &state, &fingerprint, high_water));
            if let Err(error) = written {
                tracing::warn!(%error, "durable fingerprint memo write failed; the next pass recomputes");
            }
        })
    {
        tracing::warn!(%error, "durable fingerprint memo writer could not start; the next pass recomputes");
    }
}

fn write_memo(
    conn: &Connection,
    state: &DurableState,
    fingerprint: &Digest,
    high_water: LedgerSeq,
) -> Result<()> {
    conn.execute(
        "INSERT INTO cognition_fingerprint_memos
            (option_key, row_counter, high_water, cas_stamp, files_stamp, fingerprint, computed_at)
         VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(option_key) DO UPDATE SET
            row_counter=excluded.row_counter,
            high_water=excluded.high_water,
            cas_stamp=excluded.cas_stamp,
            files_stamp=excluded.files_stamp,
            fingerprint=excluded.fingerprint,
            computed_at=excluded.computed_at",
        rusqlite::params![
            state.option_key,
            state.row_counter,
            high_water.0 as i64,
            state.cas_stamp,
            state.files_stamp,
            fingerprint.0,
            chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use anyhow::Result;
    use shenko_types::ids::EntityId;
    use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};

    use crate::store::Store;

    use super::*;

    fn fingerprint_store(name: &str) -> Result<(Store, PathBuf, PathBuf)> {
        let root = std::env::temp_dir().join(format!("shenko-fingerprint-{name}-{}", EntityId::new()));
        fs::create_dir_all(&root)?;
        let db = root.join("store.db");
        let cas = root.join("cas");
        let store = Store::open(db.clone(), cas.clone())?;
        Ok((store, db, cas))
    }

    /// Seal `count` objects and reference all of them from one committed
    /// session event, so the closure verification reads every sealed payload.
    fn seed_referenced_objects(store: &Store, count: usize, padding: usize) -> Result<()> {
        let mut roots = Vec::new();
        for index in 0..count {
            let bytes = format!("{{\"seed\":{index},\"padding\":\"{}\"}}", "x".repeat(padding))
                .into_bytes();
            let object = store
                .cas
                .seal_object(&bytes, "application/json", "test", "json", 1)?
                .object;
            roots.push(object);
        }
        let session_id = EntityId::new();
        let mut batch = WriteBatch::new();
        batch.raw_session_upserts.push(RawSession {
            session_id,
            agent_id: EntityId::new(),
            started_at: "2026-12-22T00:00:00Z".into(),
            data: "{}".into(),
        });
        batch.session_event_upserts.push(RawSessionEvent {
            event_id: EntityId::new(),
            session_id,
            seq: 1,
            event_type: "message".into(),
            role: "user".into(),
            data: serde_json::json!({"objects": roots, "seed": "fingerprint"}).to_string(),
        });
        store.commit(batch)?;
        Ok(())
    }

    #[test]
    fn unchanged_rebuild_reuses_the_durable_fingerprint_without_rereading_cas() -> Result<()> {
        let (store, db, cas) = fingerprint_store("reuse")?;
        seed_referenced_objects(&store, 4, 512)?;
        let options = CognitionSnapshotOptions::default();
        let (first, _) = store.cognition_fingerprint(&options)?;
        assert!(store.cas.payload_read_bytes() > 0, "the cold pass verifies the closure");
        drop(store);

        let reopened = Store::open(db, cas)?;
        let before = reopened.cas.payload_read_bytes();
        let (second, _) = reopened.cognition_fingerprint(&options)?;
        assert_eq!(first, second, "an unchanged rebuild reuses the verified fingerprint");
        assert_eq!(reopened.cas.payload_read_bytes(), before, "a durable hit reads no CAS payload");
        Ok(())
    }

    #[test]
    fn replicated_row_change_invalidates_the_durable_memo() -> Result<()> {
        let (store, db, cas) = fingerprint_store("row-change")?;
        seed_referenced_objects(&store, 2, 64)?;
        let options = CognitionSnapshotOptions::default();
        let (first, _) = store.cognition_fingerprint(&options)?;
        drop(store);

        let reopened = Store::open(db.clone(), cas.clone())?;
        let (second, _) = reopened.cognition_fingerprint(&options)?;
        assert_eq!(first, second);
        assert_eq!(reopened.cas.payload_read_bytes(), 0, "the reuse pass reads no payload");

        // A new referenced object advances the durable counter.
        seed_referenced_objects(&reopened, 1, 64)?;
        let (third, _) = reopened.cognition_fingerprint(&options)?;
        assert_ne!(first, third, "a replicated row change is not mistaken for no change");
        assert!(reopened.cas.payload_read_bytes() > 0, "the invalid pass re-reads the closure");
        Ok(())
    }

    #[test]
    fn unreferenced_cas_addition_invalidates_the_durable_memo() -> Result<()> {
        let (store, db, cas) = fingerprint_store("unreferenced")?;
        seed_referenced_objects(&store, 2, 64)?;
        let options = CognitionSnapshotOptions::default();
        let (first, _) = store.cognition_fingerprint(&options)?;
        drop(store);

        let reused = Store::open(db.clone(), cas.clone())?;
        let (second, _) = reused.cognition_fingerprint(&options)?;
        assert_eq!(first, second);
        assert_eq!(reused.cas.payload_read_bytes(), 0);
        // Seal an object no row references: the closure cannot see it, but
        // the CAS structural stamp must. A fresh handle proves the durable
        // layer caught it (the in-process memo has its own documented bound).
        let bytes = b"{\"unreferenced\":true}".to_vec();
        reused.cas.seal_object(&bytes, "application/json", "test", "json", 1)?;
        drop(reused);

        let fresh = Store::open(db, cas)?;
        let (third, _) = fresh.cognition_fingerprint(&options)?;
        assert_eq!(first, third, "the unreferenced object stays outside the closure");
        assert!(fresh.cas.payload_read_bytes() > 0, "the structural CAS change forced a recompute");
        Ok(())
    }

    /// Production keeps the shared writer connection busy almost constantly:
    /// every step, ingress, probe and ack commit queues on it. The pre-fix
    /// record made one non-blocking attempt and almost never won that queue —
    /// the memo table stayed empty across production runs. This test holds
    /// the real writer connection across the whole cold pass (which reads
    /// through the WAL snapshot reader and never needs it), frees it only
    /// after the single attempt has certainly missed and the contended record
    /// has deferred to its detached writer, then waits for that writer to
    /// land the memo and asserts the next incarnation reuses it without
    /// reading any CAS payload.
    #[test]
    fn durable_record_lands_while_the_writer_connection_is_busy() -> Result<()> {
        let (store, db, cas) = fingerprint_store("contention")?;
        seed_referenced_objects(&store, 2, 64)?;
        let options = CognitionSnapshotOptions::default();

        let conn = std::sync::Arc::clone(&store.ledger.conn);
        let (holding_tx, holding_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (freed_tx, freed_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            let guard = conn.lock();
            holding_tx.send(()).expect("holding signal");
            release_rx.recv().expect("release signal");
            drop(guard);
            freed_tx.send(()).expect("freed signal");
        });
        holding_rx.recv()?;

        let outcome = std::thread::scope(|scope| {
            let pass = scope.spawn(|| store.cognition_fingerprint(&options));
            // The cold pass needs no writer mutex; wait until it has certainly
            // deferred its record to the detached writer, then free the
            // connection so that writer can wake and land the memo.
            std::thread::sleep(Duration::from_millis(500));
            release_tx.send(()).expect("release signal");
            freed_rx.recv().expect("freed signal");
            pass.join()
        });
        let (fingerprint, high_water) = outcome.expect("fingerprint pass panicked")?;
        holder.join().expect("holder thread");

        // The deferred writer parked on the held connection; give it a bounded
        // deadline to wake on the freed connection and land the memo.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let memos = loop {
            let count: i64 = {
                let conn = store.ledger.conn.lock();
                conn.query_row("SELECT COUNT(*) FROM cognition_fingerprint_memos", [], |row| row.get(0))?
            };
            if count >= 1 {
                break count;
            }
            anyhow::ensure!(
                std::time::Instant::now() < deadline,
                "the memo never landed after the writer connection was freed"
            );
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(memos, 1, "the memo landed despite the held writer connection");

        drop(store);
        let reopened = Store::open(db, cas)?;
        let (second, second_high_water) = reopened.cognition_fingerprint(&options)?;
        assert_eq!(second, fingerprint, "the next incarnation reuses the landed memo");
        assert_eq!(second_high_water, high_water);
        assert_eq!(reopened.cas.payload_read_bytes(), 0, "a durable hit reads no CAS payload");
        Ok(())
    }

    #[test]
    fn replaced_cas_root_invalidates_the_durable_memo() -> Result<()> {
        let (store, db, cas) = fingerprint_store("cas-root")?;
        seed_referenced_objects(&store, 2, 64)?;
        let options = CognitionSnapshotOptions::default();
        let (first, _) = store.cognition_fingerprint(&options)?;
        drop(store);

        // Move the CAS root: the same objects under a different physical
        // root identity. The memo must not follow them across.
        let replaced = cas.with_file_name("cas-replaced");
        fs::rename(&cas, &replaced)?;
        let store2 = Store::open(db, replaced)?;
        let (second, _) = store2.cognition_fingerprint(&options)?;
        assert_eq!(first, second, "the moved objects verify to the same fingerprint");
        assert!(store2.cas.payload_read_bytes() > 0, "the replaced root does not reuse the old memo");
        Ok(())
    }

    #[test]
    fn durable_change_counter_tracks_replicated_and_retirement_writes() -> Result<()> {
        let (store, _db, _cas) = fingerprint_store("counter")?;
        let counter = || -> Result<i64> {
            let conn = store.ledger.conn.lock();
            Ok(conn.query_row(
                "SELECT value FROM cognition_stamp_counter WHERE singleton=1",
                [],
                |row| row.get(0),
            )?)
        };
        let before = counter()?;
        seed_referenced_objects(&store, 2, 64)?;
        let after_seed = counter()?;
        assert!(after_seed > before, "replicated row writes advance the counter");
        {
            let conn = store.ledger.conn.lock();
            conn.execute(
                "INSERT INTO cognition_retirements(path) VALUES(?1)",
                ["/tmp/shenko-fingerprint-counter"],
            )?;
            conn.execute(
                "DELETE FROM cognition_retirements WHERE path=?1",
                ["/tmp/shenko-fingerprint-counter"],
            )?;
        }
        let after = counter()?;
        assert!(after > after_seed, "retirement writes advance the counter");
        Ok(())
    }

    /// Diagnostic producer for the item 158 memory report: builds a
    /// synthetic store, then measures what one cold fingerprint pass
    /// retains and what reused passes read. Run with `--nocapture` for the
    /// report; SHENKO_OBSERVE_OBJECTS / SHENKO_OBSERVE_PADDING_BYTES scale
    /// the store (the default keeps the committed run small).
    #[test]
    fn observe_fingerprint_pass_memory() -> Result<()> {
        let objects: usize = std::env::var("SHENKO_OBSERVE_OBJECTS")
            .ok().and_then(|value| value.parse().ok()).unwrap_or(16);
        let padding: usize = std::env::var("SHENKO_OBSERVE_PADDING_BYTES")
            .ok().and_then(|value| value.parse().ok()).unwrap_or(1024 * 1024);
        let (store, db, cas) = fingerprint_store("observe")?;
        seed_referenced_objects(&store, objects, padding)?;
        let row_bytes: i64 = {
            let conn = store.ledger.conn.lock();
            conn.query_row(
                "SELECT COALESCE(sum(length(data)),0) FROM session_events",
                [],
                |row| row.get(0),
            )?
        };
        let options = CognitionSnapshotOptions::default();
        let rss = || -> u64 {
            std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|text| text.lines()
                    .find(|line| line.starts_with("VmRSS:"))
                    .and_then(|line| line.split_whitespace().nth(1))
                    .and_then(|value| value.parse().ok()))
                .unwrap_or(0)
        };

        let before = rss();
        let started = std::time::Instant::now();
        let (fingerprint, _) = store.cognition_fingerprint(&options)?;
        println!("cold pass: {:?}, payload bytes read: {}, RSS {} -> {} KiB",
            started.elapsed(), store.cas.payload_read_bytes(), before, rss());
        println!("synthetic store: {objects} objects x {padding} padding bytes, replicated row bytes: {row_bytes}");

        let started = std::time::Instant::now();
        let (again, _) = store.cognition_fingerprint(&options)?;
        assert_eq!(fingerprint, again);
        println!("in-process memo hit: {:?}, payload bytes read: {}",
            started.elapsed(), store.cas.payload_read_bytes());

        drop(store);
        let reopened = Store::open(db, cas)?;
        let started = std::time::Instant::now();
        let (third, _) = reopened.cognition_fingerprint(&options)?;
        assert_eq!(fingerprint, third);
        println!("durable hit (new handle): {:?}, payload bytes read: {}, RSS {} KiB",
            started.elapsed(), reopened.cas.payload_read_bytes(), rss());
        Ok(())
    }
}