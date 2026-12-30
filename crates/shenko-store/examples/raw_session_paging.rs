//! Synthetic scale probe of the real Store reader, not whole-agent latency.
//! Run the same file on the baseline and candidate with an identical row count:
//! cargo run --release -p shenko-store --example raw_session_paging --locked -- 200000
use anyhow::{Result, ensure};
use rusqlite::{Connection, params};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use std::{hint::black_box, time::Instant};

fn id(n: usize) -> EntityId {
    EntityId(uuid::Uuid::from_u128(n as u128))
}

fn main() -> Result<()> {
    let count = std::env::args()
        .nth(1)
        .map(|s| s.parse::<usize>())
        .transpose()?
        .unwrap_or(200_000);
    ensure!(count >= 1024, "at least 1024 rows are required");
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ledger.db");
    let store = Store::open(path.clone(), dir.path().join("cas"))?;
    let agent = id(count + 1);
    let mut conn = Connection::open(path)?;
    let tx = conn.transaction()?;
    {
        let mut insert = tx.prepare("INSERT INTO raw_sessions(session_id,agent_id,started_at,data) VALUES(?1,?2,'2026-12-31T00:00:00Z',?3)")?;
        let agent = agent.to_string();
        for n in 0..count {
            insert.execute(params![
                id(n).to_string(),
                agent,
                format!("{{\"source\":\"synthetic session {n}\"}}")
            ])?;
        }
    }
    tx.commit()?;
    let mut measurements = Vec::new();
    // 1 and 257 are the production external-history search/list page sizes.
    for limit in [1, 64, 257] {
        for late in [false, true] {
            let after = late.then(|| id(count - limit - 1));
            let expected_first = if late { count - limit } else { 0 };
            let mut samples = Vec::new();
            for run in 0..31 {
                let start = Instant::now();
                let page = black_box(store.raw_sessions_for_agent(agent, after, limit)?);
                let elapsed_us = start.elapsed().as_secs_f64() * 1_000_000.0;
                ensure!(
                    page.len() == limit
                        && page[0].session_id == id(expected_first)
                        && page[limit - 1].session_id == id(expected_first + limit - 1),
                    "wrong page"
                );
                if run > 0 {
                    samples.push(elapsed_us);
                }
            }
            samples.sort_by(f64::total_cmp);
            measurements.push(serde_json::json!({
                "page_size": limit, "position": if late { "tail" } else { "first" },
                "median_us": (samples[14] + samples[15]) / 2.0,
                "samples_us": samples,
            }));
        }
    }
    println!(
        "{}",
        serde_json::to_string_pretty(&serde_json::json!({
            "rows": count, "sqlite": rusqlite::version(), "measurements": measurements,
            "scope": "synthetic raw-session Store reads; fixture creation excluded; warm process; not whole-agent performance"
        }))?
    );
    Ok(())
}
