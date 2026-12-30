//! SQLite 中每行都是标准的无 delta PACK v2。合并时只重写头和校验和。
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

use anyhow::{Context, Result, ensure};
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use gix_object::{Find, Kind};
use gix_pack::data::{self, Version, entry::Header, header};
use gix_utils::progress::Discard;
use rusqlite::{Connection, OptionalExtension, params};
use tempfile::SpooledTempFile;

use super::{HASH, Id};

const DIRECT: usize = 1024 * 1024;
const MAX_OBJECT: u64 = 64 * 1024 * 1024;

pub(crate) struct Objects<'a> {
    pub db: &'a Connection,
    pub disk: &'a gix_odb::Handle,
}

impl Objects<'_> {
    pub fn get(&self, id: Id, kind: Kind) -> Result<Vec<u8>> {
        let mut bytes = Vec::new();
        let row = self
            .db
            .query_row(
                "SELECT pack,offset FROM locations JOIN tail USING(seq) WHERE oid=?1",
                [id.as_slice()],
                |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, usize>(1)?)),
            )
            .optional()?;
        if let Some((pack, offset)) = row {
            let (_, body) = checked(&pack)?;
            let raw = body.get(offset..).context("无效的尾部偏移")?;
            let entry = data::Entry::from_bytes(raw, 0, HASH)?;
            ensure!(entry.header.as_kind() == Some(kind), "尾部对象类型不符");
            ensure!(entry.decompressed_size <= MAX_OBJECT, "尾部对象超限");
            ZlibDecoder::new(&raw[entry.header_size()..])
                .take(entry.decompressed_size + 1)
                .read_to_end(&mut bytes)?;
            ensure!(
                bytes.len() as u64 == entry.decompressed_size,
                "尾部对象截断"
            );
        } else {
            let obj = self
                .disk
                .try_find(&id, &mut bytes)?
                .context("Git 对象缺失")?;
            ensure!(obj.kind == kind, "Git 对象类型不符");
        }
        ensure!(
            gix_object::compute_hash(HASH, kind, &bytes)? == id,
            "Git 对象摘要不符"
        );
        Ok(bytes)
    }
}

fn checked(pack: &[u8]) -> Result<(u32, &[u8])> {
    let size = header::SIZE;
    ensure!(pack.len() >= size + HASH.len_in_bytes(), "尾部 pack 截断");
    let (data, sum) = pack.split_at(pack.len() - HASH.len_in_bytes());
    let (version, count) = header::decode(data[..size].try_into()?)?;
    let mut hash = gix_hash::hasher(HASH);
    hash.update(data);
    ensure!(
        version == Version::V2 && hash.try_finalize()?.as_slice() == sum,
        "尾部 pack 校验失败"
    );
    Ok((count, &data[size..]))
}

/// 只缓存压缩后的前 1 MiB。超过阈值时写入匿名临时文件，保留对象偏移。
pub(crate) struct Batch<'a> {
    pub objects: Objects<'a>,
    body: SpooledTempFile,
    offsets: BTreeMap<Id, u64>,
}

impl<'a> Batch<'a> {
    pub fn new(objects: Objects<'a>) -> Self {
        Self {
            objects,
            body: tempfile::spooled_tempfile(DIRECT),
            offsets: BTreeMap::new(),
        }
    }

    pub fn put(&mut self, kind: Kind, bytes: &[u8]) -> Result<Id> {
        ensure!(bytes.len() as u64 <= MAX_OBJECT, "单个 Git 对象超限");
        let id = gix_object::compute_hash(HASH, kind, bytes)?;
        if self.offsets.contains_key(&id) {
            return Ok(id);
        }
        if gix_object::Exists::exists(self.objects.disk, &id)
            || self.objects.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM locations WHERE oid=?)",
                [id.as_slice()],
                |r| r.get::<_, bool>(0),
            )?
        {
            self.objects.get(id, kind)?;
            return Ok(id);
        }
        self.offsets.insert(id, self.body.stream_position()?);
        let header = match kind {
            Kind::Blob => Header::Blob,
            Kind::Tree => Header::Tree,
            Kind::Commit => Header::Commit,
            Kind::Tag => anyhow::bail!("不支持 tag"),
        };
        header.write_to(bytes.len() as u64, &mut self.body)?;
        let mut encoder = ZlibEncoder::new(&mut self.body, Compression::fast());
        encoder.write_all(bytes)?;
        encoder.finish()?;
        Ok(id)
    }

    pub fn append(mut self, commit: Id, dir: &Path) -> Result<u64> {
        let db = self.objects.db;
        let mut pack = finish(&mut self.body, self.offsets.len().try_into()?)?;
        let len = pack.seek(SeekFrom::End(0))?;
        pack.rewind()?;
        if len > DIRECT as u64 {
            publish(db, dir, pack)?;
        } else {
            let mut bytes = Vec::new();
            pack.read_to_end(&mut bytes)?;
            db.execute(
                "INSERT INTO tail(committed,pack) VALUES(?,?)",
                params![commit.as_slice(), bytes],
            )?;
            let seq = db.last_insert_rowid();
            let mut insert = db.prepare("INSERT INTO locations(oid,seq,offset) VALUES(?,?,?)")?;
            for (id, offset) in self.offsets {
                insert.execute(params![id.as_slice(), seq, offset])?;
            }
        }
        Ok(len)
    }
}

fn finish(body: &mut SpooledTempFile, count: u32) -> Result<SpooledTempFile> {
    let mut pack = tempfile::spooled_tempfile(DIRECT);
    let mut hash = gix_hash::hasher(HASH);
    let head = header::encode(Version::V2, count);
    pack.write_all(&head)?;
    hash.update(&head);
    body.rewind()?;
    let mut buf = [0; 32 * 1024];
    loop {
        let n = body.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        pack.write_all(&buf[..n])?;
    }
    pack.write_all(hash.try_finalize()?.as_slice())?;
    pack.rewind()?;
    Ok(pack)
}

pub(crate) fn flush_rows(db: &Connection, dir: &Path) -> Result<()> {
    let mut body = tempfile::spooled_tempfile(DIRECT);
    let mut count = 0_u32;
    let mut stmt = db.prepare("SELECT pack FROM tail ORDER BY seq")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let (n, data) = checked(row.get_ref(0)?.as_blob()?)?;
        count = count.checked_add(n).context("pack 对象过多")?;
        body.write_all(data)?;
    }
    if count != 0 {
        publish(db, dir, finish(&mut body, count)?)?;
    }
    Ok(())
}

fn publish(db: &Connection, dir: &Path, pack: impl Read) -> Result<()> {
    let stop = AtomicBool::new(false);
    let outcome = gix_pack::Bundle::write_to_directory(
        &mut BufReader::new(pack),
        Some(dir),
        &mut Discard,
        &stop,
        None::<gix_odb::Handle>,
        HASH,
        Default::default(),
    )?;
    let bundle = outcome.to_bundle().context("未生成 pack 索引")??;
    let sum = outcome.index.data_hash;
    verify(&bundle, sum)?;
    File::open(bundle.pack.path())?.sync_all()?;
    File::open(bundle.index.path())?.sync_all()?;
    File::open(dir)?.sync_all()?;
    db.execute(
        "INSERT OR IGNORE INTO pending(oid,owned) VALUES(?,?)",
        params![sum.as_slice(), outcome.keep_path.is_some()],
    )?;
    Ok(())
}

fn verify(bundle: &gix_pack::Bundle, expected: Id) -> Result<()> {
    let stop = AtomicBool::new(false);
    let sum = bundle.pack.verify_checksum(&mut Discard, &stop)?;
    bundle.index.verify_checksum(&mut Discard, &stop)?;
    ensure!(
        sum == expected && bundle.index.pack_checksum() == sum,
        "pack 与索引不符"
    );
    Ok(())
}

/// 大批次在提交时已直写，发布 ref 之前重新校验，避免只检查头提交。
pub(crate) fn verify_pending(db: &Connection, dir: &Path) -> Result<()> {
    let mut stmt = db.prepare("SELECT oid FROM pending")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id = Id::try_from(row.get_ref(0)?.as_blob()?)?;
        let bundle = gix_pack::Bundle::at(dir.join(format!("pack-{id}.pack")), HASH)?;
        verify(&bundle, id)?;
    }
    Ok(())
}

/// 仅在引用已持久化之后删除本库自己创建的 .keep。
pub(crate) fn release(db: &Connection, dir: &Path) -> Result<()> {
    let mut stmt = db.prepare("SELECT oid FROM pending WHERE owned")?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let id = Id::try_from(row.get_ref(0)?.as_blob()?)?;
        match fs::remove_file(dir.join(format!("pack-{id}.keep"))) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            result => result?,
        }
    }
    db.execute("DELETE FROM pending", [])?;
    Ok(())
}
