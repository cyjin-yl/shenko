use super::*;
use shenko_types::store::{RawSession, WriteBatch};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

fn id(n: u128) -> EntityId {
    EntityId(uuid::Uuid::from_u128(n))
}

#[test]
fn raw_session_pages_preserve_ownership_cursor_and_original_bytes() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let db = dir.path().join("ledger.db");
    let cas = dir.path().join("cas");
    let store = Store::open(db.clone(), cas.clone())?;
    let (agent, other) = (EntityId::new(), EntityId::new());
    let mut batch = WriteBatch::new();
    // Deliberately not timestamp or insertion order; nil is a valid first ID.
    for n in [8, 0, 4, 6, 2] {
        batch.raw_session_upserts.push(RawSession {
            session_id: id(n),
            agent_id: if n == 4 { other } else { agent },
            started_at: format!("2026-12-{:02}T00:00:00Z", 30 - n),
            data: format!("  {{\"source\":\"原始会话 {n}\"}}\n"),
        });
    }
    store.commit(batch)?;
    drop(store);
    let store = Store::open(db, cas)?;
    let ids =
        |rows: Vec<StoredRawSession>| rows.into_iter().map(|r| r.session_id).collect::<Vec<_>>();
    let first = store.raw_sessions_for_agent(agent, None, 2)?;
    assert_eq!(first[0].data, "  {\"source\":\"原始会话 0\"}\n");
    assert_eq!(first[0].started_at, "2026-12-30T00:00:00Z");
    assert_eq!(ids(first), [id(0), id(2)]);
    assert_eq!(
        ids(store.raw_sessions_for_agent(agent, Some(id(2)), 2)?),
        [id(6), id(8)]
    );
    assert!(
        store
            .raw_sessions_for_agent(agent, Some(id(8)), 1)?
            .is_empty()
    );
    assert_eq!(ids(store.raw_sessions_for_agent(other, None, 2)?), [id(4)]);
    // A cursor is an ordering coordinate, not a requirement that its row exists.
    assert_eq!(
        ids(store.raw_sessions_for_agent(agent, Some(id(3)), 1)?),
        [id(6)]
    );
    assert!(store.raw_sessions_for_agent(agent, None, 0)?.is_empty());
    Ok(())
}

#[test]
fn raw_session_late_page_does_not_visit_the_prefix() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let store = Store::open(dir.path().join("ledger.db"), dir.path().join("cas"))?;
    let agent = EntityId::new();
    {
        // Synthetic scale fixture only; no claim that these are committed experiences.
        let mut conn = store.ledger.conn.lock();
        let tx = conn.transaction()?;
        {
            let mut insert = tx.prepare("INSERT INTO raw_sessions(session_id,agent_id,started_at,data) VALUES(?1,?2,'2026-12-31','{}')")?;
            for n in 0..4096 {
                insert.execute(params![id(n).to_string(), agent.to_string()])?;
            }
        }
        tx.commit()?;
    }
    // Count the actual public reader's VM work, not copied SQL or wall time.
    let work = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&work);
    store.ledger.conn.lock().progress_handler(
        100,
        Some(move || {
            counter.fetch_add(1, Ordering::Relaxed);
            false
        }),
    );
    let first = store.raw_sessions_for_agent(agent, None, 64)?;
    let first_work = work.swap(0, Ordering::Relaxed);
    let last = store.raw_sessions_for_agent(agent, Some(id(4031)), 64)?;
    let last_work = work.load(Ordering::Relaxed);
    store
        .ledger
        .conn
        .lock()
        .progress_handler(0, None::<fn() -> bool>);
    assert_eq!((first.len(), last.len()), (64, 64));
    assert_eq!(last[0].session_id, id(4032));
    assert_eq!(last[63].session_id, id(4095));
    assert!(
        last_work <= first_work * 2 + 4,
        "late page must seek, not rescan 4032 rows: first={first_work}, late={last_work} (100 VM instructions/tick)"
    );
    Ok(())
}
