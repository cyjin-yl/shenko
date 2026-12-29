//! Packed physical form of settled stream fragments.
//!
//! A model writes a few characters at a time, and every fragment is durable
//! before it is shown. On a real installation 1.9 million fragments held 13 MB
//! of text and took 1.5 GB: each row repeats five ids, and four b-trees repeat
//! the row. Once the step that produced them is over, fragments are only read
//! as a whole message, so a block of them is stored as one compressed object.
//!
//! This is a storage form only. Every fragment keeps its key, text, commit and
//! time, and a reader receives the same rows in the same order.

use std::collections::BTreeSet;

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::error::ShenkoError;
use shenko_types::ids::EntityId;

use crate::store::{Store, storage_error};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS stream_packs (
    pack_id INTEGER PRIMARY KEY,
    source TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    last_commit INTEGER NOT NULL,
    data BLOB NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_stream_packs_commit ON stream_packs(source, agent_id, last_commit);
CREATE TABLE IF NOT EXISTS stream_pack_messages (
    source TEXT NOT NULL, agent_id TEXT NOT NULL, message_id TEXT NOT NULL, pack_id INTEGER NOT NULL,
    PRIMARY KEY (source, agent_id, message_id, pack_id)
) WITHOUT ROWID;
";

/// Fragments in one pack: about a hundred messages. Similar neighbours are
/// what makes the text small, and one pack is still read in milliseconds.
const BLOCK: usize = 8192;
/// More rows than this are rewritten at once when the store opens.
const BACKLOG: i64 = 16 * BLOCK as i64;
const LEVEL: i32 = 15;
const MAX_PACK_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Source { Text, Reasoning }

impl Source {
    fn name(self) -> &'static str { match self { Self::Text => "text", Self::Reasoning => "reasoning" } }
    fn table(self) -> &'static str {
        match self { Self::Text => "subject_output_parts", Self::Reasoning => "inspect_reasoning_parts" }
    }
    pub(crate) fn columns(self) -> &'static str {
        match self {
            Self::Text => "stream_id,request_id,attempt_id,message_id,part_id,part_revision,content_kind,terminal,chunk_seq,content,commit_seq,created_at",
            Self::Reasoning => "stream_id,request_id,attempt_id,message_id,'','','',0,chunk_seq,content,commit_seq,created_at",
        }
    }

    /// Live replay and packing must agree on the first row of an active step.
    pub(crate) fn first_step_commit(self, conn: &Connection, agent: &str, step: &str) -> Result<Option<i64>, ShenkoError> {
        let sql = match self {
            // Imported text may retain mixed-case UUIDs. Without named seeks
            // SQLite can scan every replay entry of the agent to answer MIN.
            Self::Text => "SELECT MIN(first) FROM (
                SELECT MIN(commit_seq) AS first FROM subject_output_parts INDEXED BY idx_subject_output_parts_origin
                 WHERE agent_id=?1 AND message_id=lower(?2)
                UNION ALL
                SELECT MIN(commit_seq) FROM subject_output_parts INDEXED BY idx_subject_output_parts_capitals
                 WHERE agent_id=?1 AND lower(message_id)=lower(?2) AND message_id<>lower(message_id))",
            // Inspect rows are written locally using EntityId::to_string().
            Self::Reasoning => "SELECT MIN(commit_seq) FROM inspect_reasoning_parts
                 WHERE agent_id=?1 AND message_id=lower(?2)",
        };
        conn.prepare_cached(sql).map_err(storage_error)?
            .query_row([agent, step], |row| row.get(0)).map_err(storage_error)
    }
}

/// One stored fragment with the exact text of every column.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Fragment {
    pub stream: String, pub request: String, pub attempt: String, pub message: String,
    pub part: String, pub revision: String, pub kind: String, pub terminal: i64,
    pub chunk_seq: i64, pub content: String, pub commit_seq: i64, pub created_at: String,
}

impl Fragment {
    pub(crate) fn read(row: &rusqlite::Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self { stream: row.get(0)?, request: row.get(1)?, attempt: row.get(2)?, message: row.get(3)?,
            part: row.get(4)?, revision: row.get(5)?, kind: row.get(6)?, terminal: row.get(7)?,
            chunk_seq: row.get(8)?, content: row.get(9)?, commit_seq: row.get(10)?, created_at: row.get(11)? })
    }

    /// The replay order of the receiving ledger.
    pub fn position(&self) -> (i64, &str, &str, &str, i64) {
        (self.commit_seq, &self.stream, &self.message, &self.part, self.chunk_seq)
    }
}

/// Neighbouring fragments that share everything but their text and counters.
/// Counters are kept as steps, which are nearly all the same small number.
#[derive(Serialize, Deserialize)]
struct Run {
    ids: [String; 7],
    terminal: i64,
    chunks: Vec<i64>,
    commits: Vec<i64>,
    times: Vec<(String, u32)>,
    text: Vec<String>,
}

fn append(mut run: Run, f: &Fragment, chunk: &mut i64, commit: &mut i64) -> Run {
    run.chunks.push(f.chunk_seq - *chunk);
    run.commits.push(f.commit_seq - *commit);
    (*chunk, *commit) = (f.chunk_seq, f.commit_seq);
    match run.times.last_mut() {
        Some((at, count)) if *at == f.created_at => *count += 1,
        _ => run.times.push((f.created_at.clone(), 1)),
    }
    run.text.push(f.content.clone());
    run
}

fn encode(fragments: &[Fragment]) -> Result<Vec<u8>, ShenkoError> {
    let mut runs: Vec<Run> = Vec::new();
    let (mut chunk, mut commit) = (0, 0);
    for f in fragments {
        let ids = [&f.stream, &f.request, &f.attempt, &f.message, &f.part, &f.revision, &f.kind];
        let run = match runs.pop() {
            Some(run) if run.terminal == f.terminal && run.ids.iter().eq(ids) => run,
            earlier => {
                runs.extend(earlier);
                (chunk, commit) = (0, 0);
                Run { ids: ids.map(Clone::clone), terminal: f.terminal, chunks: vec![], commits: vec![], times: vec![], text: vec![] }
            }
        };
        runs.push(append(run, f, &mut chunk, &mut commit));
    }
    let plain = serde_json::to_vec(&runs).map_err(storage_error)?;
    let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), LEVEL).map_err(storage_error)?;
    encoder.include_checksum(true).map_err(storage_error)?;
    std::io::Write::write_all(&mut encoder, &plain).map_err(storage_error)?;
    let data = encoder.finish().map_err(storage_error)?;
    // The rows are removed after this, so prove that they come back.
    if decode(&data)? != fragments {
        return Err(ShenkoError::storage("packed stream fragments differ from their rows"));
    }
    Ok(data)
}

fn decode(data: &[u8]) -> Result<Vec<Fragment>, ShenkoError> {
    let reader = std::io::Read::take(zstd::stream::read::Decoder::new(data).map_err(storage_error)?, MAX_PACK_BYTES);
    let runs: Vec<Run> = serde_json::from_reader(std::io::BufReader::new(reader)).map_err(storage_error)?;
    let mut out = Vec::new();
    for run in runs {
        let times: Vec<&String> = run.times.iter().flat_map(|(at, n)| std::iter::repeat_n(at, *n as usize)).collect();
        if run.chunks.len() != run.text.len() || run.commits.len() != run.text.len() || times.len() != run.text.len() {
            return Err(ShenkoError::storage("packed stream fragments are incomplete"));
        }
        let [stream, request, attempt, message, part, revision, kind] = run.ids;
        let (mut chunk, mut commit) = (0, 0);
        for (i, content) in run.text.into_iter().enumerate() {
            chunk += run.chunks[i];
            commit += run.commits[i];
            out.push(Fragment { stream: stream.clone(), request: request.clone(), attempt: attempt.clone(),
                message: message.clone(), part: part.clone(), revision: revision.clone(), kind: kind.clone(),
                terminal: run.terminal, chunk_seq: chunk, content, commit_seq: commit, created_at: times[i].clone() });
        }
    }
    Ok(out)
}

/// The text of every fragment in one pack, for readers that look for
/// references in stored text.
pub(crate) fn texts(data: &[u8]) -> Result<Vec<String>, ShenkoError> {
    Ok(decode(data)?.into_iter().map(|fragment| fragment.content).collect())
}

/// The packed fragments of one message.
pub(crate) fn message(conn: &Connection, source: Source, agent: &str, message: &str) -> Result<Vec<Fragment>, ShenkoError> {
    let mut query = conn.prepare_cached("SELECT p.data FROM stream_pack_messages m JOIN stream_packs p ON p.pack_id=m.pack_id
        WHERE m.source=?1 AND m.agent_id=?2 AND m.message_id=?3 ORDER BY p.last_commit, p.pack_id").map_err(storage_error)?;
    let mut rows = query.query(params![source.name(), agent, message]).map_err(storage_error)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(storage_error)? {
        out.extend(decode(row.get_ref(0).map_err(storage_error)?.as_blob().map_err(storage_error)?)?
            .into_iter().filter(|f| f.message == message));
    }
    Ok(out)
}

/// Visit packed fragments at or after one commit in replay order until the visitor stops.
pub(crate) fn since(conn: &Connection, source: Source, agent: &str, commit: i64,
    mut visit: impl FnMut(Fragment) -> bool) -> Result<(), ShenkoError> {
    let mut query = conn.prepare_cached("SELECT data FROM stream_packs WHERE source=?1 AND agent_id=?2 AND last_commit>=?3
        ORDER BY last_commit, pack_id").map_err(storage_error)?;
    let mut rows = query.query(params![source.name(), agent, commit]).map_err(storage_error)?;
    while let Some(row) = rows.next().map_err(storage_error)? {
        for fragment in decode(row.get_ref(0).map_err(storage_error)?.as_blob().map_err(storage_error)?)? {
            if fragment.commit_seq >= commit && !visit(fragment) { return Ok(()); }
        }
    }
    Ok(())
}

/// The last packed commit of one agent, zero when nothing is packed.
pub(crate) fn last_commit(conn: &Connection, source: Source, agent: &str) -> Result<i64, ShenkoError> {
    conn.query_row("SELECT COALESCE(MAX(last_commit),0) FROM stream_packs WHERE source=?1 AND agent_id=?2",
        params![source.name(), agent], |row| row.get(0)).map_err(storage_error)
}

/// Agents with packed fragments of one kind.
pub(crate) fn agents(conn: &Connection, source: Source) -> Result<Vec<String>, ShenkoError> {
    conn.prepare("SELECT DISTINCT agent_id FROM stream_packs WHERE source=?1 ORDER BY agent_id").map_err(storage_error)?
        .query_map([source.name()], |row| row.get(0)).map_err(storage_error)?.collect::<rusqlite::Result<_>>().map_err(storage_error)
}

fn store_pack(tx: &Connection, source: Source, agent: &str, fragments: &[Fragment]) -> Result<(), ShenkoError> {
    let Some(last) = fragments.last() else { return Ok(()) };
    tx.execute("INSERT INTO stream_packs(source,agent_id,last_commit,data) VALUES(?1,?2,?3,?4)",
        params![source.name(), agent, last.commit_seq, encode(fragments)?]).map_err(storage_error)?;
    let pack = tx.last_insert_rowid();
    for message in fragments.iter().map(|f| &f.message).collect::<BTreeSet<_>>() {
        tx.execute("INSERT INTO stream_pack_messages VALUES(?1,?2,?3,?4)", params![source.name(), agent, message, pack])
            .map_err(storage_error)?;
    }
    Ok(())
}

/// The first commit of the step now in progress; its fragments stay as rows.
fn current_step_commit(conn: &Connection, source: Source, agent: &str) -> Result<i64, ShenkoError> {
    let Some(step): Option<String> = conn.query_row(
        "SELECT next_step_id FROM subject_branch_heads WHERE agent_id=?1",
        [agent], |row| row.get(0),
    ).optional().map_err(storage_error)? else { return Ok(i64::MAX); };
    Ok(source.first_step_commit(conn, agent, &step)?.unwrap_or(i64::MAX))
}

/// Pack the oldest full block of settled rows, if there is one.
fn pack_block(tx: &Transaction<'_>, source: Source, agent: &str) -> Result<bool, ShenkoError> {
    let boundary = current_step_commit(tx, source, agent)?;
    let mut rowids = Vec::new();
    let mut fragments = Vec::new();
    {
        let mut query = tx.prepare_cached(&format!("SELECT {},rowid FROM {} WHERE agent_id=?1 AND commit_seq<?2
            ORDER BY commit_seq,stream_id,message_id,{}chunk_seq LIMIT ?3", source.columns(), source.table(),
            if source == Source::Text { "part_id," } else { "" })).map_err(storage_error)?;
        let mut rows = query.query(params![agent, boundary, BLOCK as i64]).map_err(storage_error)?;
        while let Some(row) = rows.next().map_err(storage_error)? {
            fragments.push(Fragment::read(row).map_err(storage_error)?);
            rowids.push(row.get::<_, i64>(12).map_err(storage_error)?);
        }
    }
    if fragments.len() < BLOCK { return Ok(false); }
    store_pack(tx, source, agent, &fragments)?;
    let mut delete = tx.prepare_cached(&format!("DELETE FROM {} WHERE rowid=?1", source.table())).map_err(storage_error)?;
    for rowid in rowids { delete.execute([rowid]).map_err(storage_error)?; }
    Ok(true)
}

impl Store {
    /// Pack one block of fragments whose step is over. Called after a stream
    /// ends, so the rows never grow past about one block of each kind.
    pub fn pack_settled_fragments(&self, agent: EntityId) -> Result<(), ShenkoError> {
        self.ledger.with_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            for source in [Source::Text, Source::Reasoning] {
                // The count reads one short index; most calls end here.
                let rows: i64 = conn.query_row(&format!("SELECT count(*) FROM {}", source.table()), [], |row| row.get(0)).map_err(storage_error)?;
                if rows < BLOCK as i64 { continue; }
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
                pack_block(&tx, source, &agent.to_string())?;
                tx.commit().map_err(storage_error)?;
            }
            Ok(())
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }
}

/// Rewrite a large unpacked history in one pass when the store opens. Removing
/// millions of rows one by one would visit four b-trees for each of them.
pub(crate) fn pack_backlog(conn: &mut Connection) -> anyhow::Result<bool> {
    let mut changed = false;
    for source in [Source::Text, Source::Reasoning] {
        let span: Option<i64> = conn.query_row(&format!("SELECT (SELECT rowid FROM {0} ORDER BY rowid DESC LIMIT 1)
            - (SELECT rowid FROM {0} ORDER BY rowid LIMIT 1)", source.table()), [], |row| row.get(0))?;
        if span.unwrap_or(0) < BACKLOG { continue; }
        let started = std::time::Instant::now();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((kept, packs)) = rewrite(&tx, source)? else { continue };
        tx.commit()?;
        changed = true;
        tracing::info!(table = source.table(), packs, kept, elapsed_ms = started.elapsed().as_millis() as u64, "packed settled stream fragments");
    }
    Ok(changed)
}

fn rewrite(tx: &Transaction<'_>, source: Source) -> anyhow::Result<Option<(usize, usize)>> {
    use std::collections::{BTreeMap, btree_map::Entry};
    struct Pending { boundary: i64, last: i64, rows: Vec<Fragment> }
    let mut agents: BTreeMap<String, Pending> = BTreeMap::new();
    let mut packs = 0;
    {
        let mut query = tx.prepare(&format!("SELECT {},agent_id FROM {} ORDER BY rowid", source.columns(), source.table()))?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let agent: String = row.get(12)?;
            let fragment = Fragment::read(row)?;
            let pending = match agents.entry(agent.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(Pending { boundary: current_step_commit(tx, source, &agent)?,
                    last: last_commit(tx, source, &agent)?, rows: Vec::new() }),
            };
            // Rows are appended in commit order. Anything else is left to the
            // block-by-block path, which sorts.
            if fragment.commit_seq < pending.last { return Ok(None); }
            pending.last = fragment.commit_seq;
            pending.rows.push(fragment);
            // Every row of the block's last commit has to be here to be ordered.
            if pending.rows.len() > BLOCK && pending.rows[BLOCK - 1].commit_seq < pending.last.min(pending.boundary) {
                pending.rows.sort_by(|a, b| a.position().cmp(&b.position()));
                store_pack(tx, source, &agent, &pending.rows[..BLOCK])?;
                pending.rows.drain(..BLOCK);
                packs += 1;
            }
        }
    }
    let columns = match source {
        Source::Text => "stream_id,request_id,attempt_id,message_id,part_id,part_revision,content_kind,terminal,chunk_seq,content,commit_seq,created_at,agent_id",
        Source::Reasoning => "stream_id,request_id,attempt_id,message_id,chunk_seq,content,commit_seq,created_at,agent_id",
    };
    tx.execute_batch(&format!("DROP TABLE {}", source.table()))?;
    tx.execute_batch(crate::output_parts::OUTPUT_PARTS_SCHEMA)?;
    crate::cognition::fingerprint::install_stamp_schema(tx)?;
    let mut kept = 0;
    let mut insert = tx.prepare(&format!("INSERT INTO {}({columns}) VALUES({})", source.table(),
        vec!["?"; columns.split(',').count()].join(",")))?;
    for (agent, pending) in &agents {
        for f in &pending.rows {
            match source {
                Source::Text => insert.execute(params![f.stream, f.request, f.attempt, f.message, f.part, f.revision, f.kind,
                    f.terminal, f.chunk_seq, f.content, f.commit_seq, f.created_at, agent])?,
                Source::Reasoning => insert.execute(params![f.stream, f.request, f.attempt, f.message,
                    f.chunk_seq, f.content, f.commit_seq, f.created_at, agent])?,
            };
            kept += 1;
        }
    }
    Ok(Some((kept, packs)))
}

/// Whether the row or a packed fragment already holds this key.
pub(crate) fn text_fragment(conn: &Connection, agent: &str, key: (&str, &str, &str, i64)) -> Result<Option<Fragment>, ShenkoError> {
    let (stream, message_id, part, chunk) = key;
    let row = conn.prepare_cached(&format!("SELECT {} FROM subject_output_parts WHERE agent_id=?1 AND stream_id=?2
        AND message_id=?3 AND part_id=?4 AND chunk_seq=?5", Source::Text.columns())).map_err(storage_error)?
        .query_row(params![agent, stream, message_id, part, chunk], Fragment::read).optional().map_err(storage_error)?;
    if row.is_some() { return Ok(row); }
    Ok(message(conn, Source::Text, agent, message_id)?.into_iter()
        .find(|f| f.stream == stream && f.part == part && f.chunk_seq == chunk))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::output_parts::{OutputPartAdmission, StoredOutputPart};

    const MESSAGES: usize = 220;
    const CHUNKS: usize = 80;

    fn id(kind: &str, n: usize) -> EntityId { EntityId::derived(kind, n.to_string().as_bytes()) }

    /// A long history written the way the stream sink writes it, one commit per fragment.
    fn history(store: &Store, agent: EntityId) {
        let mut conn = store.ledger.conn.lock();
        let tx = conn.transaction().unwrap();
        for n in 0..MESSAGES * CHUNKS {
            let (m, chunk) = (n / CHUNKS, n % CHUNKS);
            let ids = [id("stream", m), id("request", m), id("attempt", m), id("message", m)].map(|id| id.to_string());
            for table in ["subject_output_parts", "inspect_reasoning_parts"] {
                let seq = 1 + 2 * n as i64 + i64::from(table == "inspect_reasoning_parts");
                let part = if table == "subject_output_parts" { ("part_id,part_revision,content_kind,", "'text/0','r1','inspect_content',") } else { ("", "") };
                tx.execute(&format!("INSERT INTO {table}(agent_id,stream_id,request_id,attempt_id,message_id,{}chunk_seq,content,commit_seq,created_at)
                    VALUES(?1,?2,?3,?4,?5,{}?6,?7,?8,?9)", part.0, part.1),
                    params![agent.to_string(), ids[0], ids[1], ids[2], ids[3], chunk as i64, format!("第{m}轮，第{chunk}段"), seq,
                        format!("2026-12-24 08:{:02}:{:02}", m % 60, chunk % 60)]).unwrap();
            }
        }
        tx.commit().unwrap();
    }

    fn seen(store: &Store, agent: EntityId) -> (Vec<String>, String) {
        let show = |p: &StoredOutputPart| format!("{:?} {} {}", p.part, p.commit_seq, p.created_at);
        // Small pages cross every boundary between packs and rows.
        let (mut parts, mut cursor) = (Vec::new(), None);
        loop {
            let page = store.output_parts_after(agent, cursor.as_ref(), 1000).unwrap();
            let Some(last) = page.last() else { break };
            cursor = Some(last.into());
            parts.extend(page.iter().map(show));
        }
        let conn = store.ledger.conn.lock();
        let archived = format!("{:?}", crate::cognition::rows::archive_rows(&conn).unwrap());
        (parts, archived)
    }

    #[test]
    fn packing_and_live_replay_agree_on_an_imported_active_step() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("s.db"), dir.path().join("cas"))?;
        let agent = id("agent", 0);
        let step = "aBcDef00-0000-4000-8000-123456789abc";
        {
            let conn = store.ledger.conn.lock();
            conn.execute("INSERT INTO subject_branch_heads(agent_id,branch_id,next_step_id,data,updated_commit_seq)
                VALUES(?1,?2,?3,'{}',1)", params![agent.to_string(), id("branch", 0).to_string(), step.to_ascii_uppercase()])?;
            // A full block, ending with two chunks of one imported commit.
            conn.execute("WITH RECURSIVE chunks(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM chunks WHERE n<?4)
                INSERT INTO subject_output_parts(agent_id,stream_id,request_id,attempt_id,message_id,part_id,
                    part_revision,chunk_seq,content,commit_seq)
                SELECT ?1,?2,?2,?2,CASE WHEN n<?4-1 THEN ?2 ELSE ?3 END,'text/0','r1',
                    CASE WHEN n<?4-1 THEN n-1 ELSE n-(?4-1) END,'x',min(n,?4-1) FROM chunks",
                params![agent.to_string(), id("previous", 0).to_string(), step, BLOCK as i64])?;
        }
        store.pack_settled_fragments(agent)?;
        let cursor = store.live_output_replay_start(agent)?.unwrap();
        let first = store.output_parts_after(agent, Some(&cursor), 1)?.remove(0);
        let second = store.output_parts_after(agent, Some(&(&first).into()), 1)?.remove(0);
        assert_eq!(first.part.message_id.to_string(), step.to_ascii_lowercase());
        assert_eq!((first.part.chunk_seq, second.part.chunk_seq), (0, 1));
        assert_eq!(first.commit_seq, second.commit_seq);

        store.ledger.conn.lock().execute("UPDATE subject_branch_heads SET next_step_id=?1", [id("next", 0).to_string()])?;
        store.pack_settled_fragments(agent)?;
        let idle = store.live_output_replay_start(agent)?.unwrap();
        // An unreadable older pack must still fail a full replay, but no
        // idle poll starting strictly after its last commit should decode it.
        assert_eq!(store.ledger.conn.lock().execute("UPDATE stream_packs SET data=x'00' WHERE source='text'", [])?, 1);
        assert!(store.output_parts_after(agent, None, 1).is_err());
        assert!(store.output_parts_after(agent, Some(&idle), 1)?.is_empty());
        Ok(())
    }

    #[test]
    fn packed_fragments_read_as_the_rows_they_were() {
        for at_open in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let store = Store::open(dir.path().join("s.db"), dir.path().join("cas")).unwrap();
            let agent = id("agent", 0);
            history(&store, agent);
            let before = seen(&store, agent);
            assert_eq!(before.0.len(), MESSAGES * CHUNKS);

            if at_open {
                let mut conn = store.ledger.conn.lock();
                let tx = conn.transaction().unwrap();
                for source in [Source::Text, Source::Reasoning] { assert_eq!(rewrite(&tx, source).unwrap().unwrap().1, 2); }
                tx.commit().unwrap();
            } else {
                for _ in 0..3 { store.pack_settled_fragments(agent).unwrap(); }
            }
            {
                let conn = store.ledger.conn.lock();
                for source in [Source::Text, Source::Reasoning] {
                    let rows: usize = conn.query_row(&format!("SELECT count(*) FROM {}", source.table()), [], |r| r.get(0)).unwrap();
                    assert_eq!(rows, MESSAGES * CHUNKS - 2 * BLOCK);
                    let bytes: usize = conn.query_row("SELECT sum(length(data)) FROM stream_packs WHERE source=?1", [source.name()], |r| r.get(0)).unwrap();
                    assert!(bytes < 2 * BLOCK * 8, "{bytes} bytes for {} fragments", 2 * BLOCK);
                    let first = message(&conn, source, &agent.to_string(), &id("message", 0).to_string()).unwrap();
                    assert_eq!(first.iter().map(|f| f.chunk_seq).collect::<Vec<_>>(), (0..CHUNKS as i64).collect::<Vec<_>>());
                }
            }
            assert!(seen(&store, agent) == before, "packing changed what a reader sees");

            // A repeated write still meets the packed fact.
            let mut again = store.output_parts_after(agent, None, 1).unwrap().remove(0).part;
            assert!(matches!(store.append_output_part(agent, &again).unwrap(), OutputPartAdmission::Replayed(commit) if commit.seq.0 == 1));
            again.content.push('x');
            assert!(matches!(store.append_output_part(agent, &again).unwrap(), OutputPartAdmission::Conflict));
        }
    }
}
