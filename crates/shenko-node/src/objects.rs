//! The physical form of the objects this Node keeps.
//!
//! The digest, the length and every reference name the original bytes. A row
//! with `compressed` holds them as their length and one zstd frame. A step's
//! plan names its tools twice, and a page of SQLite is a separate read, so the
//! frame is made here over the whole object. Rows written before storage
//! schema 13 keep their plain bytes.

use anyhow::{Context as _, Result, ensure};
use rusqlite::{Connection, DatabaseName, OptionalExtension, Row, params};
use shenko_types::object::Digest;

pub(crate) const COMPRESSED_OBJECTS_SCHEMA: &str =
    "ALTER TABLE objects ADD COLUMN compressed INTEGER NOT NULL DEFAULT 0;";

/// A smaller object shares its page with others. A larger one, such as an
/// installed program, is sent to a peer in many ranges of its plain bytes.
const COMPRESSED_BYTES: std::ops::RangeInclusive<usize> = 1024..=32 * 1024 * 1024;
const LENGTH_BYTES: usize = 8;
const LEVEL: i32 = 3;

pub(crate) fn insert(conn: &Connection, digest: &Digest, bytes: &[u8]) -> Result<()> {
    let frame = compress(bytes)?;
    conn.prepare_cached("INSERT INTO objects(digest,bytes,compressed) VALUES(?1,?2,?3)")?
        .execute(params![digest.0, frame.as_deref().unwrap_or(bytes), frame.is_some()])?;
    Ok(())
}

/// The original bytes. The caller checks them against the digest it trusts.
pub(crate) fn read(conn: &Connection, digest: &Digest) -> Result<Option<Vec<u8>>> {
    conn.prepare_cached("SELECT bytes,compressed FROM objects WHERE digest=?1")?
        .query_row([&digest.0], stored).optional()?.map(restore).transpose()
}

pub(crate) fn read_at(conn: &Connection, row: i64) -> Result<Option<Vec<u8>>> {
    conn.prepare_cached("SELECT bytes,compressed FROM objects WHERE rowid=?1")?
        .query_row([row], stored).optional()?.map(restore).transpose()
}

/// The original length, without reading the object.
pub(crate) fn length(conn: &Connection, digest: &Digest) -> Result<Option<u64>> {
    let Some((row, length, compressed)) = position(conn, digest)? else { return Ok(None) };
    if !compressed { return Ok(Some(length)); }
    let mut original = [0; LENGTH_BYTES];
    content(conn, row)?.read_at_exact(&mut original, 0).context("stored object frame has no length")?;
    Ok(Some(u64::from_le_bytes(original)))
}

/// At most `count` of the original bytes from `offset` on.
pub(crate) fn read_range(conn: &Connection, digest: &Digest, offset: usize, count: usize) -> Result<Option<Vec<u8>>> {
    let Some((row, length, compressed)) = position(conn, digest)? else { return Ok(None) };
    let length = usize::try_from(length)?;
    if compressed {
        return Ok(read_at(conn, row)?.map(|bytes| bytes.into_iter().skip(offset).take(count).collect()));
    }
    let mut bytes = vec![0; length.saturating_sub(offset).min(count)];
    if !bytes.is_empty() { content(conn, row)?.read_at_exact(&mut bytes, offset)?; }
    Ok(Some(bytes))
}

/// Row, stored length and whether that is a frame.
fn position(conn: &Connection, digest: &Digest) -> Result<Option<(i64, u64, bool)>> {
    Ok(conn.prepare_cached("SELECT rowid,length(bytes),compressed FROM objects WHERE digest=?1")?
        .query_row([&digest.0], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).optional()?)
}

fn content(conn: &Connection, row: i64) -> rusqlite::Result<rusqlite::blob::Blob<'_>> {
    conn.blob_open(DatabaseName::Main, "objects", "bytes", row, true)
}

fn stored(row: &Row<'_>) -> rusqlite::Result<(Vec<u8>, bool)> { Ok((row.get(0)?, row.get(1)?)) }

fn compress(bytes: &[u8]) -> Result<Option<Vec<u8>>> {
    if !COMPRESSED_BYTES.contains(&bytes.len()) { return Ok(None); }
    let mut frame = u64::try_from(bytes.len())?.to_le_bytes().to_vec();
    frame.extend(zstd::bulk::compress(bytes, LEVEL)?);
    Ok((frame.len() < bytes.len() - bytes.len() / 8).then_some(frame))
}

fn restore((bytes, compressed): (Vec<u8>, bool)) -> Result<Vec<u8>> {
    if !compressed { return Ok(bytes); }
    let (length, frame) = bytes.split_first_chunk::<LENGTH_BYTES>().context("stored object frame has no length")?;
    let length = usize::try_from(u64::from_le_bytes(*length))?;
    // The frame states the same length, so a damaged row cannot ask for memory.
    ensure!(zstd::zstd_safe::get_frame_content_size(frame).ok().flatten() == Some(length as u64),
        "stored object frame is damaged");
    zstd::bulk::decompress(frame, length).context("stored object frame is damaged")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every reader gives back the original bytes and length, whichever form a
    /// row has, and a damaged frame is an error instead of other bytes.
    #[test]
    fn an_object_reads_the_same_in_either_form() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let node = crate::Node::open(&dir.path().join("node"))?;
        let conn = &node.conn;
        let tools = r#"{"name":"memory.write","description":"Keep a page."},"#.repeat(4000).into_bytes();
        let random: Vec<u8> = (0..200u32).flat_map(|n| *blake3::hash(&n.to_le_bytes()).as_bytes()).collect();
        for (bytes, compressed) in [(&tools, true), (&random, false), (&b"small".to_vec(), false), (&Vec::new(), false)] {
            let digest = Digest::blake3(bytes);
            insert(conn, &digest, bytes)?;
            let (row, stored, form) = position(conn, &digest)?.context("row")?;
            assert_eq!(form, compressed);
            assert!(!compressed || stored * 50 < bytes.len() as u64, "{stored} of {}", bytes.len());
            assert_eq!(read(conn, &digest)?.as_ref(), Some(bytes));
            assert_eq!(read_at(conn, row)?.as_ref(), Some(bytes));
            assert_eq!(length(conn, &digest)?, Some(bytes.len() as u64));
            for offset in [0, 3000, bytes.len()] {
                let expected: Vec<u8> = bytes.iter().skip(offset).take(4096).copied().collect();
                assert_eq!(read_range(conn, &digest, offset, 4096)?, Some(expected));
            }
        }
        let digest = Digest::blake3(&tools);
        conn.execute_batch("CREATE TEMP TABLE frame AS SELECT digest,bytes FROM objects")?;
        for damage in ["x'00'", "zeroblob(64)", "substr(bytes,1,40)"] {
            conn.execute(&format!("UPDATE objects SET bytes=(SELECT {damage} FROM frame WHERE digest=?1) WHERE digest=?1"), [&digest.0])?;
            assert!(read(conn, &digest).is_err(), "{damage}");
        }
        conn.execute("UPDATE objects SET bytes=(SELECT bytes FROM frame WHERE digest=?1) WHERE digest=?1", [&digest.0])?;
        assert_eq!(read(conn, &digest)?, Some(tools));
        assert_eq!(read(conn, &Digest::blake3(b"absent"))?, None);
        Ok(())
    }
}
