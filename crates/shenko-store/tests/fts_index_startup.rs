//! FTS index reconciliation on store open: intact reopens skip the full
//! integrity scan, while fresh, crashed, older-build and out-of-sync indexes
//! still build or repair.
use rusqlite::Connection;
use shenko_store::{MemoryEntry, SessionEventFilter, Store};
use shenko_types::ids::EntityId;
use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};
use std::cell::RefCell;
use std::path::PathBuf;

thread_local! {
    static TRACED_SQL: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

fn record_trace(sql: &str) {
    TRACED_SQL.with(|traced| traced.borrow_mut().push(sql.to_owned()));
}

fn trace_run_migrations(conn: &mut Connection) -> Vec<String> {
    TRACED_SQL.with(|traced| traced.borrow_mut().clear());
    conn.trace(Some(record_trace));
    shenko_store::migrations::run_migrations(conn).unwrap();
    conn.trace(None);
    TRACED_SQL.with(|traced| traced.borrow().clone())
}

fn integrity_checks(traced: &[String]) -> usize {
    traced
        .iter()
        .filter(|sql| sql.to_ascii_lowercase().contains("integrity-check"))
        .count()
}

fn rebuilds(traced: &[String]) -> usize {
    traced
        .iter()
        .filter(|sql| sql.to_ascii_lowercase().contains("'rebuild'"))
        .count()
}

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
    cas: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tag: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!("shenko-fts-startup-{tag}-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    Fixture {
        db: dir.join("shenko.db"),
        cas: dir.join("cas"),
        dir,
    }
}

fn session(session_id: EntityId, agent_id: EntityId) -> RawSession {
    RawSession {
        session_id,
        agent_id,
        started_at: "2026-12-29T00:00:00Z".into(),
        data: "{}".into(),
    }
}

fn event(event_id: EntityId, session_id: EntityId, seq: i64, token: &str) -> RawSessionEvent {
    RawSessionEvent {
        event_id,
        session_id,
        seq,
        event_type: "user".into(),
        role: "user".into(),
        data: serde_json::json!({ "text": token }).to_string(),
    }
}

struct Seeded {
    session_id: EntityId,
    last_event_id: EntityId,
    last_entry_id: EntityId,
}

fn seed_store(
    store: &Store,
    memory_first: &str,
    memory_last: &str,
    event_first: &str,
    event_last: &str,
) -> Seeded {
    let agent = EntityId::new();
    let first_entry = MemoryEntry::new(agent, format!("{memory_first} memory row"));
    let last_entry = MemoryEntry::new(agent, format!("{memory_last} memory row"));
    store.insert_memory_entry(&first_entry).unwrap();
    store.insert_memory_entry(&last_entry).unwrap();

    let session_id = EntityId::new();
    let first_event_id = EntityId::new();
    let last_event_id = EntityId::new();
    let mut batch = WriteBatch::new();
    batch.raw_session_upserts.push(session(session_id, agent));
    batch
        .session_event_upserts
        .push(event(first_event_id, session_id, 1, event_first));
    batch
        .session_event_upserts
        .push(event(last_event_id, session_id, 2, event_last));
    store.commit(batch).unwrap();

    Seeded {
        session_id,
        last_event_id,
        last_entry_id: last_entry.entry_id,
    }
}

fn fts_match_count(conn: &Connection, table: &str, token: &str) -> i64 {
    conn.query_row(
        &format!("SELECT count(*) FROM {table} WHERE {table} MATCH ?1"),
        [token],
        |row| row.get(0),
    )
    .unwrap()
}

#[test]
fn intact_reopen_skips_full_fts_integrity_check() {
    let fx = fixture("intact");
    let seeded = {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        assert!(store.capabilities.fts5_available);
        seed_store(
            &store,
            "IntactMemoryFirst",
            "IntactMemoryLast",
            "IntactEventFirst",
            "IntactEventLast",
        )
    };
    let mut conn = Connection::open(&fx.db).unwrap();
    let traced = trace_run_migrations(&mut conn);
    assert_eq!(
        integrity_checks(&traced),
        0,
        "an intact reopen must not walk the full FTS index: {traced:#?}"
    );
    assert_eq!(
        rebuilds(&traced),
        0,
        "an intact reopen must not rebuild the FTS index: {traced:#?}"
    );
    let marked: i64 = conn
        .query_row(
            "SELECT count(*) FROM fts_index_state WHERE verified_version=1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(marked, 2);
    drop(conn);

    let reopened = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
    assert_eq!(reopened.search_memory("IntactMemoryFirst", 5).unwrap().len(), 1);
    let hits = reopened
        .search_session_events(
            seeded.session_id,
            "IntactEventLast",
            &SessionEventFilter::default(),
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, seeded.last_event_id);
    let conn = Connection::open(&fx.db).unwrap();
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "IntactMemoryFirst"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "IntactEventFirst"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "IntactEventLast"),
        1
    );
}

#[test]
fn missing_marker_verifies_both_indexes_once_then_skips() {
    let fx = fixture("marker");
    {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        seed_store(
            &store,
            "MarkerMemoryFirst",
            "MarkerMemoryLast",
            "MarkerEventFirst",
            "MarkerEventLast",
        );
    }
    let mut conn = Connection::open(&fx.db).unwrap();
    conn.execute_batch("DELETE FROM fts_index_state;").unwrap();
    let first = trace_run_migrations(&mut conn);
    assert_eq!(
        integrity_checks(&first),
        2,
        "a missing marker must trigger one full check per index: {first:#?}"
    );
    let second = trace_run_migrations(&mut conn);
    assert_eq!(
        integrity_checks(&second),
        0,
        "after the marker is recorded, reopen skips the check: {second:#?}"
    );
}

#[test]
fn fresh_database_builds_both_fts_indexes() {
    let fx = fixture("fresh");
    {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        assert!(store.capabilities.fts5_available);
        seed_store(
            &store,
            "FreshMemoryToken",
            "FreshMemoryOther",
            "FreshEventToken",
            "FreshEventOther",
        );
    }
    let conn = Connection::open(&fx.db).unwrap();
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "FreshMemoryToken"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "FreshEventToken"),
        0
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "FreshEventToken"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "FreshMemoryToken"),
        0
    );
}

#[test]
fn crash_between_create_and_rebuild_is_repaired_on_open() {
    let fx = fixture("crash");
    let seeded = {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        seed_store(
            &store,
            "CrashMemoryToken",
            "CrashMemoryOther",
            "CrashEventOther",
            "CrashEventToken",
        )
    };
    {
        let conn = Connection::open(&fx.db).unwrap();
        conn.execute_batch(
            "INSERT INTO memory_entries_fts(memory_entries_fts) VALUES('delete-all');
             INSERT INTO session_events_fts(session_events_fts) VALUES('delete-all');
             DELETE FROM fts_index_state;",
        )
        .unwrap();
    }
    let reopened = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
    assert_eq!(reopened.search_memory("CrashMemoryToken", 5).unwrap().len(), 1);
    let hits = reopened
        .search_session_events(
            seeded.session_id,
            "CrashEventToken",
            &SessionEventFilter::default(),
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, seeded.last_event_id);
    let conn = Connection::open(&fx.db).unwrap();
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "CrashMemoryToken"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "CrashEventToken"),
        1
    );
}

#[test]
fn older_build_without_sync_triggers_is_repaired() {
    let fx = fixture("old-triggers");
    let seeded = {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        seed_store(
            &store,
            "OldMemoryFirst",
            "OldMemoryLast",
            "OldEventFirst",
            "OldEventLast",
        )
    };
    {
        let conn = Connection::open(&fx.db).unwrap();
        conn.execute_batch(
            "DROP TRIGGER memory_entries_ai;
             DROP TRIGGER memory_entries_ad;
             DROP TRIGGER memory_entries_au;
             DROP TRIGGER session_events_fts_ai;
             DROP TRIGGER session_events_fts_ad;
             DROP TRIGGER session_events_fts_au;
             DROP TABLE fts_index_state;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_entries (entry_id, agent_id, kind, content, created_at_ms)
             VALUES (?1, ?2, 'note', 'OldMemoryBehindIndex', 1)",
            rusqlite::params![EntityId::new().to_string(), EntityId::new().to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_events (event_id, session_id, seq, event_type, role, data)
             VALUES (?1, ?2, 3, 'user', 'user', ?3)",
            rusqlite::params![
                EntityId::new().to_string(),
                seeded.session_id.to_string(),
                serde_json::json!({"text":"OldEventBehindIndex"}).to_string()
            ],
        )
        .unwrap();
    }
    let reopened = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
    assert_eq!(reopened.search_memory("OldMemoryBehindIndex", 5).unwrap().len(), 1);
    let hits = reopened
        .search_session_events(
            seeded.session_id,
            "OldEventBehindIndex",
            &SessionEventFilter::default(),
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    let conn = Connection::open(&fx.db).unwrap();
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "OldMemoryBehindIndex"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "OldEventBehindIndex"),
        1
    );
    let triggers: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger'
              AND name IN ('memory_entries_ai', 'memory_entries_ad', 'memory_entries_au',
                           'session_events_fts_ai', 'session_events_fts_ad', 'session_events_fts_au')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(triggers, 6);
}

#[test]
fn missing_triggers_are_detected_even_when_marker_is_current() {
    let fx = fixture("missing-triggers");
    let seeded = {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        seed_store(
            &store,
            "MarkedMemoryFirst",
            "MarkedMemoryLast",
            "MarkedEventFirst",
            "MarkedEventLast",
        )
    };
    {
        let conn = Connection::open(&fx.db).unwrap();
        conn.execute_batch(
            "DROP TRIGGER memory_entries_ai;
             DROP TRIGGER session_events_fts_ai;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memory_entries (entry_id, agent_id, kind, content, created_at_ms)
             VALUES (?1, ?2, 'note', 'MarkedMemoryBehindIndex', 1)",
            rusqlite::params![EntityId::new().to_string(), EntityId::new().to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_events (event_id, session_id, seq, event_type, role, data)
             VALUES (?1, ?2, 3, 'user', 'user', ?3)",
            rusqlite::params![
                EntityId::new().to_string(),
                seeded.session_id.to_string(),
                serde_json::json!({"text":"MarkedEventBehindIndex"}).to_string()
            ],
        )
        .unwrap();
    }
    let reopened = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
    assert_eq!(reopened.search_memory("MarkedMemoryBehindIndex", 5).unwrap().len(), 1);
    let hits = reopened
        .search_session_events(
            seeded.session_id,
            "MarkedEventBehindIndex",
            &SessionEventFilter::default(),
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    let conn = Connection::open(&fx.db).unwrap();
    let triggers: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='trigger'
              AND name IN ('memory_entries_ai', 'session_events_fts_ai')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(triggers, 2);
}

#[test]
fn out_of_sync_fts_tail_is_detected_and_repaired() {
    let fx = fixture("tail");
    let seeded = {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        seed_store(
            &store,
            "SyncMemoryHead",
            "SyncMemoryTail",
            "SyncEventHead",
            "SyncEventTail",
        )
    };
    {
        let conn = Connection::open(&fx.db).unwrap();
        conn.execute(
            "INSERT INTO memory_entries_fts(memory_entries_fts, rowid, content)
             SELECT 'delete', rowid, content FROM memory_entries WHERE entry_id=?1",
            [seeded.last_entry_id.to_string()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO session_events_fts(session_events_fts, rowid, data)
             SELECT 'delete', rowid, data FROM session_events WHERE event_id=?1",
            [seeded.last_event_id.to_string()],
        )
        .unwrap();
        let conn_max: (i64, i64) = conn
            .query_row(
                "SELECT (SELECT coalesce(max(rowid), 0) FROM memory_entries),
                        (SELECT coalesce(max(id), 0) FROM memory_entries_fts_docsize)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_ne!(conn_max.0, conn_max.1);
    }
    let reopened = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
    assert_eq!(reopened.search_memory("SyncMemoryTail", 5).unwrap().len(), 1);
    let hits = reopened
        .search_session_events(
            seeded.session_id,
            "SyncEventTail",
            &SessionEventFilter::default(),
        )
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].event_id, seeded.last_event_id);
    let conn = Connection::open(&fx.db).unwrap();
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "SyncMemoryTail"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "SyncEventTail"),
        1
    );
}

fn miss_in_place_updates(fx: &Fixture) {
    {
        let store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
        seed_store(
            &store,
            "BeforeMemory",
            "MemoryTail",
            "BeforeEvent",
            "EventTail",
        );
    }
    let conn = Connection::open(&fx.db).unwrap();
    let tails = || -> (i64, i64) {
        conn.query_row(
            "SELECT (SELECT max(rowid) FROM memory_entries),
                    (SELECT max(rowid) FROM session_events)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
    };
    let before = tails();
    conn.execute_batch(
        r#"DROP TRIGGER memory_entries_au;
           DROP TRIGGER session_events_fts_au;
           UPDATE memory_entries SET content='AfterMemory' WHERE rowid=(SELECT min(rowid) FROM memory_entries);
           UPDATE session_events SET data='{"text":"AfterEvent"}' WHERE seq=1;"#,
    )
    .unwrap();
    assert_eq!(tails(), before);
    assert_eq!(
        fts_match_count(&conn, "memory_entries_fts", "BeforeMemory"),
        1
    );
    assert_eq!(
        fts_match_count(&conn, "session_events_fts", "BeforeEvent"),
        1
    );
}

fn assert_updates_repaired(fx: &Fixture) {
    let _store = Store::open(fx.db.clone(), fx.cas.clone()).unwrap();
    let conn = Connection::open(&fx.db).unwrap();
    for (table, old, new) in [
        ("memory_entries_fts", "BeforeMemory", "AfterMemory"),
        ("session_events_fts", "BeforeEvent", "AfterEvent"),
    ] {
        assert_eq!(fts_match_count(&conn, table, new), 1, "{table}");
        assert_eq!(fts_match_count(&conn, table, old), 0, "{table}");
    }
}

#[test]
fn missing_update_triggers_are_detected_with_unchanged_rowid_tails() {
    let fx = fixture("missed-updates");
    miss_in_place_updates(&fx);
    assert_updates_repaired(&fx);
}

#[test]
fn interrupted_repair_rolls_back_trigger_creation_before_reopen() {
    let fx = fixture("interrupted-updates");
    miss_in_place_updates(&fx);
    {
        let mut conn = Connection::open(&fx.db).unwrap();
        // Fail the final marker upsert after each rebuild. FTS migrations are
        // best effort, so run_migrations still succeeds.
        conn.execute_batch(
            "CREATE TEMP TRIGGER interrupt_repair BEFORE INSERT ON fts_index_state
             BEGIN SELECT RAISE(ABORT, 'interrupt repair'); END;",
        )
        .unwrap();
        assert_eq!(rebuilds(&trace_run_migrations(&mut conn)), 2);
        let restored: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type='trigger'
                 AND name IN ('memory_entries_au', 'session_events_fts_au')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(restored, 0);
    }
    assert_updates_repaired(&fx);
}
