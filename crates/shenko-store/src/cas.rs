//! Content-addressed object store.
//! Objects are immutable; locators may change.
use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use anyhow::Result;
use parking_lot::RwLock;
use shenko_types::object::{Digest, ObjectRef, SchemaRef, SealedObjectRef};
use shenko_types::error::ShenkoError;

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SyncedLink {
    dev: u64,
    ino: u64,
    ctime: i64,
    ctime_nsec: i64,
}

#[cfg(unix)]
impl SyncedLink {
    fn from_metadata(meta: &fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

pub struct ContentStore {
    base: PathBuf,
    /// Payload bytes this handle's closure/fingerprint read paths have read
    /// (`read_object`, `verified_object_path` and the streaming traversal).
    /// Diagnostics and tests use it to prove a reused fingerprint really
    /// skipped the CAS; GC scans and prefix reads are deliberately not
    /// counted here.
    payload_read_bytes: AtomicU64,
    /// Directory links whose ancestor directories THIS `ContentStore` already
    /// durably synced (`sync_directory`). Keyed by exact `(dev, ino, ctime)`
    /// so any unlink, replacement, or in-place mutation invalidates the entry;
    /// full disk-byte verification (`verify_file`) ALWAYS runs unconditionally.
    #[cfg(unix)]
    synced_links: RwLock<HashMap<Digest, SyncedLink>>,
}

/// Bound on remembered synced links. The map is only a skip-fsync cache: a
/// forgotten entry costs one redundant directory sync, never correctness.
/// Unbounded, it kept one entry for every object a long-running process ever
/// sealed (pupu seals many objects per action, for days).
#[cfg(unix)]
const SYNCED_LINKS_CAPACITY: usize = 16_384;

#[cfg(unix)]
fn remember_synced(map: &mut HashMap<Digest, SyncedLink>, digest: Digest, link: SyncedLink) {
    if map.len() >= SYNCED_LINKS_CAPACITY && !map.contains_key(&digest) {
        map.clear();
    }
    map.insert(digest, link);
}

/// Provisional child references for one internal graph construction. There is
/// no SealedObjectRef here: only seal_graph_root can finish the directory
/// barrier and then publish the root through the ordinary durable path.
pub(super) struct PendingObjectGraph<'a> {
    cas: &'a ContentStore,
    // Every object has two digest shards. The set is bounded by that fixed
    // directory namespace, not by the number of historical objects.
    directories: BTreeSet<(Reverse<usize>, PathBuf)>,
    #[cfg(unix)]
    pending_synced: Vec<(Digest, SyncedLink)>,
}

impl PendingObjectGraph<'_> {
    pub(super) fn write_object(
        &mut self, data: &[u8], media_type: &str, namespace: &str,
        codec_name: &str, codec_major: u32,
    ) -> Result<ObjectRef, ShenkoError> {
        let cas = self.cas;
        let digest = Digest::blake3(data);
        let path = cas.object_path(&digest)?;
        let directories = &mut self.directories;
        #[cfg(unix)]
        let pending_synced = &mut self.pending_synced;
        cas.write_object_bytes(data, &digest, &path, |path, _synced_link| {
            let parent = path.parent().ok_or_else(||
                io::Error::new(io::ErrorKind::InvalidInput, "CAS object has no parent"))?;
            for directory in parent.ancestors() {
                directories.insert((Reverse(directory.components().count()), directory.to_path_buf()));
                if directory == cas.base { break; }
            }
            #[cfg(unix)]
            if let Some(link) = _synced_link {
                pending_synced.push((digest.clone(), link));
            }
            Ok(())
        })?;
        Ok(ContentStore::object_reference(&path, digest, data.len() as u64,
            media_type, namespace, codec_name, codec_major))
    }

    fn finish(self) -> io::Result<()> {
        // write_object_bytes already attempted each owned staging unlink.
        // Sync all leaf links before their ancestors, including CAS base last.
        for (_, directory) in self.directories {
            sync_directory(&directory)?;
        }
        #[cfg(unix)]
        if !self.pending_synced.is_empty() {
            let mut synced = self.cas.synced_links.write();
            for (digest, link) in self.pending_synced {
                remember_synced(&mut synced, digest, link);
            }
        }
        Ok(())
    }
}

impl ContentStore {
    /// Attach to an existing object directory without creating or syncing it.
    /// Used by inspection commands that must not initialize installation state.
    pub fn open_existing(base: PathBuf) -> Result<Self, ShenkoError> {
        if !base.is_dir() {
            return Err(ShenkoError::not_found("CAS directory does not exist"));
        }
        Ok(Self {
            base,
            payload_read_bytes: AtomicU64::new(0),
            #[cfg(unix)]
            synced_links: RwLock::new(HashMap::new()),
        })
    }

    pub fn new(base: PathBuf) -> Result<Self, ShenkoError> {
        fs::create_dir_all(&base)
            .map_err(|error| ShenkoError::storage(format!("CAS directory creation: {error}")))?;
        // A newly created CAS root may itself have newly created parents.
        // Sync the whole ancestry once, before admitting durable objects.
        for directory in base.ancestors() {
            sync_directory(directory)
                .map_err(|error| ShenkoError::storage(format!("CAS directory sync: {error}")))?;
        }
        Ok(Self {
            base,
            payload_read_bytes: AtomicU64::new(0),
            #[cfg(unix)]
            synced_links: RwLock::new(HashMap::new()),
        })
    }

    /// Payload bytes this handle read through its closure/fingerprint paths.
    pub fn payload_read_bytes(&self) -> u64 {
        self.payload_read_bytes.load(Ordering::Relaxed)
    }

    /// Count payload bytes a shared closure traversal read through a raw
    /// handle (the streaming reader bypasses [`Self::read_object`]).
    pub(crate) fn record_payload_bytes(&self, bytes: u64) {
        self.payload_read_bytes.fetch_add(bytes, Ordering::Relaxed);
    }

    fn object_path(&self, digest: &Digest) -> Result<PathBuf, ShenkoError> {
        // Validate BEFORE slicing or resolving paths. A Digest is deserialized
        // from untrusted nested objects too; its wrapper alone proves nothing.
        let hex = digest.0.strip_prefix("blake3:").filter(|hex| {
            hex.len() == 64 && hex.bytes().all(|byte|
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        }).ok_or_else(|| ShenkoError::conflict("CAS digest must be canonical blake3 lowercase hex"))?;
        Ok(self.base.join(&hex[..2]).join(&hex[2..4]).join(hex))
    }

    #[cfg(unix)]
    fn is_link_synced(&self, digest: &Digest, link: SyncedLink) -> bool {
        self.synced_links.read().get(digest).copied() == Some(link)
    }

    #[cfg(unix)]
    fn record_synced_link(&self, digest: &Digest, link: SyncedLink) {
        remember_synced(&mut self.synced_links.write(), digest.clone(), link);
    }

    pub fn seal_object(
        &self,
        data: &[u8],
        media_type: &str,
        namespace: &str,
        codec_name: &str,
        codec_major: u32,
    ) -> Result<SealedObjectRef, ShenkoError> {
        let digest = Digest::blake3(data);
        let path = self.object_path(&digest)?;
        self.write_object_bytes(data, &digest, &path, |path, _link| {
            self.sync_object_directories(path)?;
            #[cfg(unix)]
            if let Some(link) = _link {
                self.record_synced_link(&digest, link);
            }
            Ok(())
        })?;

        Ok(SealedObjectRef {
            object: Self::object_reference(&path, digest, data.len() as u64,
                media_type, namespace, codec_name, codec_major),
            sealed_at: chrono::Utc::now(),
            sealed_commit: shenko_types::commit::CommitRef {
                ledger_id: shenko_types::ids::EntityId::nil(),
                seq: shenko_types::ids::LedgerSeq::ZERO,
            },
        })
    }

    /// The control predecessor builder keeps provisional references inside
    /// this closure. Its serialized root is not published until every child
    /// directory barrier succeeds. The caller must retain its existing CAS
    /// publication custody; no lease is acquired beneath an enclosing lock.
    pub(super) fn seal_graph_root(
        &self, media_type: &str, namespace: &str, codec_name: &str, codec_major: u32,
        build: impl FnOnce(&mut PendingObjectGraph<'_>) -> Result<Vec<u8>>,
    ) -> Result<SealedObjectRef> {
        let mut graph = PendingObjectGraph {
            cas: self,
            directories: BTreeSet::new(),
            #[cfg(unix)]
            pending_synced: Vec::new(),
        };
        let root = build(&mut graph)?;
        graph.finish().map_err(|error| ShenkoError::storage(format!("CAS graph directory sync: {error}")))?;
        Ok(self.seal_object(&root, media_type, namespace, codec_name, codec_major)?)
    }

    fn write_object_bytes(
        &self, data: &[u8], digest: &Digest, path: &Path,
        #[cfg(unix)] directories: impl FnOnce(&Path, Option<SyncedLink>) -> io::Result<()>,
        #[cfg(not(unix))] directories: impl FnOnce(&Path, Option<()>) -> io::Result<()>,
    ) -> Result<(), ShenkoError> {
        let result = match fs::File::open(path) {
            Ok(mut existing) => {
                // Always verify full on-disk bytes even for deduplicated hits;
                // only skip redundant ancestor directory fsyncs when this
                // ContentStore already synced the exact same (dev, ino, ctime).
                verify_file(&mut existing, digest, data.len() as u64).and_then(|meta| {
                    #[cfg(unix)]
                    {
                        let link = SyncedLink::from_metadata(&meta);
                        if self.is_link_synced(digest, link) {
                            return Ok(());
                        }
                        directories(path, Some(link))
                    }
                    #[cfg(not(unix))]
                    {
                        let _ = meta;
                        directories(path, None)
                    }
                })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let temporary = self.base.join(format!(".object-{}", shenko_types::ids::EntityId::new()));
                let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
                    .map_err(|error| ShenkoError::storage(format!("CAS staging creation: {error}")))?;
                let result = (|| {
                    output.write_all(data)?;
                    output.sync_all()?;
                    self.link_temporary(&temporary, path, digest, data.len() as u64)?;
                    directories(path, None)
                })();
                drop(output);
                // Cleanup owns only a staging file successfully created here.
                let _ = fs::remove_file(&temporary);
                #[cfg(unix)]
                if result.is_ok()
                    && let Ok(meta) = fs::metadata(path)
                {
                    // Record link metadata AFTER removing the staging link so
                    // the st_nlink decrement's ctime update is captured on the
                    // first deduplicated hit.
                    self.record_synced_link(digest, SyncedLink::from_metadata(&meta));
                }
                result
            }
            Err(error) => Err(error),
        };
        result.map_err(|error| ShenkoError::storage(format!("CAS object sealing: {error}")))
    }

    fn object_reference(
        path: &Path, digest: Digest, bytes: u64, media_type: &str,
        namespace: &str, codec_name: &str, codec_major: u32,
    ) -> ObjectRef {
        ObjectRef {
            digest,
            bytes,
            media_type: media_type.to_string(),
            store_namespace: namespace.to_string(),
            locator: format!("file://{}", path.display()),
            codec: SchemaRef {
                name: codec_name.to_string(),
                major: codec_major,
                digest: Digest::blake3(codec_name.as_bytes()),
            },
        }
    }

    /// A reference to an object this store already holds. Owners that keep
    /// their own durable references — document rows, not sealings — declare
    /// their objects through this instead of sealing them again.
    pub fn object_ref(
        &self,
        digest: &Digest,
        bytes: u64,
        media_type: &str,
        namespace: &str,
        codec_name: &str,
        codec_major: u32,
    ) -> Result<ObjectRef, ShenkoError> {
        let path = self.object_path(digest)?;
        Ok(Self::object_reference(
            &path,
            digest.clone(),
            bytes,
            media_type,
            namespace,
            codec_name,
            codec_major,
        ))
    }

    /// Seal a full stream with fixed-size memory, for execution output that
    /// must not be loaded into an inline normalized result. A unique staging
    /// file is published without replacing any existing content-addressed
    /// object; interrupted attempts do not reserve a deterministic filename.
    pub fn seal_reader(
        &self,
        reader: &mut impl Read,
        media_type: &str,
        namespace: &str,
        codec_name: &str,
        codec_major: u32,
    ) -> Result<SealedObjectRef, ShenkoError> {
        let temporary = self.base.join(format!(".stream-{}", shenko_types::ids::EntityId::new()));
        let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)
            .map_err(|error| ShenkoError::storage(format!("CAS staging creation: {error}")))?;
        let result = (|| -> std::io::Result<(Digest, u64)> {
            let mut buffer = [0u8; 64 * 1024];
            let mut hash = blake3::Hasher::new();
            let mut bytes = 0u64;
            loop {
                let count = match reader.read(&mut buffer) {
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                    other => other?,
                };
                if count == 0 { break; }
                output.write_all(&buffer[..count])?;
                hash.update(&buffer[..count]);
                bytes += count as u64;
            }
            output.sync_all()?;
            let digest = Digest(format!("blake3:{}", hash.finalize().to_hex()));
            let destination = self.object_path(&digest)
                .map_err(|error| std::io::Error::other(error.to_string()))?;
            self.publish_temporary(&temporary, &destination, &digest, bytes)?;
            Ok((digest, bytes))
        })();
        drop(output);
        // Only this invocation's unpredictable staging name is removed.
        let _ = fs::remove_file(&temporary);
        let (digest, bytes) = result.map_err(|error| ShenkoError::storage(format!("CAS stream sealing: {error}")))?;
        Ok(SealedObjectRef {
            object: ObjectRef {
                locator: format!("file://{}", self.object_path(&digest)?.display()),
                digest,
                bytes,
                media_type: media_type.into(),
                store_namespace: namespace.into(),
                codec: SchemaRef {
                    name: codec_name.into(),
                    major: codec_major,
                    digest: Digest::blake3(codec_name.as_bytes()),
                },
            },
            sealed_at: chrono::Utc::now(),
            sealed_commit: shenko_types::commit::CommitRef::new(
                shenko_types::ids::EntityId::nil(), shenko_types::ids::LedgerSeq::ZERO,
            ),
        })
    }

    /// Re-admit an object this CAS already holds, without restaging its bytes.
    /// Like a deduplicated `seal_object` hit, the full on-disk bytes are
    /// verified and the directory entries made durable. `Ok(false)` means the
    /// object is absent and must be sealed from its source.
    pub fn readmit_existing(&self, digest: &Digest, bytes: u64) -> Result<bool, ShenkoError> {
        let path = self.object_path(digest)?;
        let mut existing = match fs::File::open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(ShenkoError::storage(format!("CAS object open: {error}"))),
        };
        let result = verify_file(&mut existing, digest, bytes).and_then(|_meta| {
            #[cfg(unix)]
            {
                let link = SyncedLink::from_metadata(&_meta);
                if !self.is_link_synced(digest, link) {
                    self.sync_object_directories(&path)?;
                    self.record_synced_link(digest, link);
                }
            }
            #[cfg(not(unix))]
            self.sync_object_directories(&path)?;
            Ok(())
        });
        result.map_err(|error| ShenkoError::storage(format!("CAS object re-admission: {error}")))?;
        Ok(true)
    }

    /// The stored length of an object, or `None` when this CAS holds none.
    pub fn object_len(&self, digest: &Digest) -> Result<Option<u64>, ShenkoError> {
        let path = self.object_path(digest)?;
        match fs::metadata(&path) {
            Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
            Ok(_) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(ShenkoError::storage(format!("cas stat {digest}: {error}"))),
        }
    }

    /// The first `limit` bytes of an object, without reading the rest.
    pub fn read_prefix(&self, digest: &Digest, limit: usize) -> Result<Vec<u8>, ShenkoError> {
        let path = self.object_path(digest)?;
        let file = fs::File::open(&path).map_err(|e| ShenkoError::not_found(format!("cas read {digest}: {e}")))?;
        let mut prefix = Vec::with_capacity(limit.min(1 << 20));
        file.take(limit as u64)
            .read_to_end(&mut prefix)
            .map_err(|e| ShenkoError::storage(format!("cas read {digest}: {e}")))?;
        Ok(prefix)
    }

    pub fn read_object(&self, digest: &Digest) -> Result<Vec<u8>, ShenkoError> {
        let path = self.object_path(digest)?;
        let bytes = fs::read(&path).map_err(|e| ShenkoError::not_found(format!("cas read {digest}: {e}")))?;
        self.payload_read_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        Ok(bytes)
    }

    /// Which of the wanted digests this object names, in one streaming read
    /// however many are wanted.
    pub(crate) fn digest_matches(
        &self,
        object: &Digest,
        wanted: &DigestSearch,
        found: &mut HashSet<Digest>,
    ) -> Result<(), ShenkoError> {
        let path = self.object_path(object)?;
        let mut file = fs::File::open(path)
            .map_err(|error| ShenkoError::storage(format!("CAS object scan: {error}")))?;
        let mut buffer = vec![0u8; 64 * 1024 + DIGEST_TEXT_BYTES - 1];
        // The tail of the previous part, in case a digest crosses into this one.
        let mut kept = 0;
        loop {
            let read = file.read(&mut buffer[kept..])
                .map_err(|error| ShenkoError::storage(format!("CAS object scan: {error}")))?;
            if read == 0 { return Ok(()); }
            let filled = kept + read;
            wanted.find(&buffer[..filled], found);
            kept = filled.min(DIGEST_TEXT_BYTES - 1);
            buffer.copy_within(filled - kept..filled, 0);
        }
    }

    /// Audit a digest in this CAS with bounded streaming reads. The caller
    /// verifies the complete length/hash; no historical locator is followed.
    pub(crate) fn open_retained_object(&self, digest: &Digest) -> io::Result<fs::File> {
        let path = self.object_path(digest).map_err(io::Error::other)?;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        options.open(path)
    }

    /// Read at most 1 MiB authenticated by a separately trusted index. This
    /// verifies the requested range, NOT the unread remainder of the object.
    /// Resolve only in this CAS; an exported locator is never a read authority.
    pub fn read_indexed_range(
        &self,
        object: &Digest,
        object_bytes: u64,
        offset: u64,
        bytes: usize,
        range_digest: &Digest,
    ) -> Result<Vec<u8>, ShenkoError> {
        if bytes > 1024 * 1024 || offset.checked_add(bytes as u64).is_none_or(|end| end > object_bytes) {
            return Err(ShenkoError::conflict("CAS indexed range exceeds its bounds"));
        }
        let path = self.object_path(object)?;
        let result = (|| -> io::Result<Vec<u8>> {
            let mut options = fs::OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let mut file = options.open(path)?;
            let metadata = file.metadata()?;
            if !metadata.is_file() || metadata.len() != object_bytes {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "CAS indexed object size/type mismatch"));
            }
            file.seek(SeekFrom::Start(offset))?;
            let mut result = vec![0; bytes];
            file.read_exact(&mut result)?;
            if Digest::blake3(&result) != *range_digest {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "CAS indexed range digest mismatch"));
            }
            Ok(result)
        })();
        result.map_err(|error| ShenkoError::storage(format!("CAS indexed read: {error}")))
    }

    /// Resolve immutable content in THIS store, never a historical locator.
    pub fn verified_object_path(&self, object: &ObjectRef) -> Result<PathBuf, ShenkoError> {
        let path = self.object_path(&object.digest)?;
        let mut file = fs::File::open(&path)
            .map_err(|error| ShenkoError::storage(format!("CAS object open: {error}")))?;
        verify_file(&mut file, &object.digest, object.bytes)
            .map_err(|error| ShenkoError::storage(format!("CAS object verification: {error}")))?;
        // `verify_file` proves it read exactly `object.bytes`; count them.
        self.payload_read_bytes.fetch_add(object.bytes, Ordering::Relaxed);
        Ok(path)
    }

    fn publish_temporary(&self, temporary: &Path, destination: &Path, digest: &Digest, bytes: u64) -> io::Result<()> {
        self.link_temporary(temporary, destination, digest, bytes)?;
        self.sync_object_directories(destination)?;
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(destination) {
            self.record_synced_link(digest, SyncedLink::from_metadata(&meta));
        }
        Ok(())
    }

    fn link_temporary(&self, temporary: &Path, destination: &Path, digest: &Digest, bytes: u64) -> io::Result<()> {
        fs::create_dir_all(destination.parent().expect("CAS object has a parent"))?;
        match fs::hard_link(temporary, destination) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                verify_file(&mut fs::File::open(destination)?, digest, bytes)?;
            }
            Err(error) => return Err(error),
        }
        Ok(())
    }

    fn sync_object_directories(&self, path: &Path) -> io::Result<()> {
        // Publication can race another writer creating either shard. Sync
        // each link up to the already admitted root, not only the leaf.
        for directory in path.parent().expect("CAS object has a parent").ancestors() {
            sync_directory(directory)?;
            if directory == self.base { break; }
        }
        Ok(())
    }

    pub fn object_exists(&self, digest: &Digest) -> bool {
        self.object_path(digest).is_ok_and(|path| path.exists())
    }

    pub fn object_size(&self, digest: &Digest) -> Option<u64> {
        fs::metadata(self.object_path(digest).ok()?).ok().map(|m| m.len())
    }

    /// The admitted object directory. Callers that reason about the whole
    /// store (root-aware reclamation) need the root and the names of the
    /// in-progress staging entries, not only single-digest lookups.
    pub fn base(&self) -> &Path {
        &self.base
    }

    /// Every published object digest, ascending. Staging files (`.object-*`,
    /// `.stream-*`) are in-progress writers and are NOT objects, so they are
    /// never returned: a caller that must refuse while a publication is in
    /// flight has to inspect them explicitly.
    pub fn object_digests(&self) -> Result<Vec<Digest>, ShenkoError> {
        let mut digests = Vec::new();
        self.for_each_object_file(|name, _entry| {
            digests.push(Digest(format!("blake3:{name}")));
            Ok(())
        })?;
        digests.sort();
        digests.dedup();
        Ok(digests)
    }

    /// Structural fingerprint of this store for cheap change detection: the
    /// physical root identity plus every published object's name, length,
    /// timestamps and inode, hashed in streaming order. Payload bytes are
    /// never read or retained — one entry is hashed at a time — so an
    /// unchanged store costs directory metadata, not closure content.
    /// Publication, re-admission, removal or replacement of any object, or a
    /// different CAS root, changes the stamp; staging entries of in-progress
    /// writers are skipped exactly like [`Self::object_digests`] skips them.
    pub fn structural_stamp(&self) -> Result<blake3::Hash, ShenkoError> {
        use std::os::unix::fs::MetadataExt;
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"shenko-cas-structural-stamp/1\n");
        hasher.update(self.base.as_os_str().as_encoded_bytes());
        hasher.update(b"\0");
        let root = fs::metadata(&self.base)
            .map_err(|error| ShenkoError::storage(format!("CAS structural stamp root: {error}")))?;
        hasher.update(&root.dev().to_le_bytes());
        hasher.update(&root.ino().to_le_bytes());
        self.for_each_object_file(|name, entry| {
            let metadata = entry.metadata()
                .map_err(|error| ShenkoError::storage(format!("CAS structural stamp: {error}")))?;
            hasher.update(name.as_bytes());
            hasher.update(b"\t");
            for value in [metadata.len() as i64, metadata.mtime(), metadata.mtime_nsec(),
                metadata.ctime(), metadata.ctime_nsec(), metadata.ino() as i64] {
                hasher.update(&value.to_le_bytes());
            }
            hasher.update(b"\n");
            Ok(())
        })?;
        Ok(hasher.finalize())
    }

    /// Visit every published object file, shard by shard, in enumeration
    /// order. Every directory level is visited in sorted-name order, so the
    /// walk is deterministic regardless of the filesystem's readdir order:
    /// [`Self::structural_stamp`] hashes this order and must not change when
    /// the CAS state does not. Staging files (`.object-*`, `.stream-*`),
    /// malformed names and names that are not their own digest's shard path
    /// are in-progress or non-object state and are never yielded.
    fn for_each_object_file(
        &self,
        mut visit: impl FnMut(&str, &fs::DirEntry) -> Result<(), ShenkoError>,
    ) -> Result<(), ShenkoError> {
        let shards = match Self::sorted_dir(&self.base) {
            Ok(shards) => shards,
            Err(error) => return Err(ShenkoError::storage(format!("CAS enumeration: {error}"))),
        };
        for shard in shards {
            let prefix = shard.file_name();
            let prefix = prefix.to_str().unwrap_or_default();
            if prefix.len() != 2 || !prefix.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) {
                continue;
            }
            let object_entries = match Self::sorted_dir(&shard.path()) {
                Ok(object_entries) => object_entries,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(ShenkoError::storage(format!("CAS enumeration: {error}"))),
            };
            for object_entry in object_entries {
                let second = object_entry.file_name();
                let second = second.to_str().unwrap_or_default();
                if second.len() != 2 || !second.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()) {
                    continue;
                }
                let objects = match Self::sorted_dir(&object_entry.path()) {
                    Ok(objects) => objects,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(ShenkoError::storage(format!("CAS enumeration: {error}"))),
                };
                for object in objects {
                    let name = object.file_name();
                    let Some(name) = name.to_str() else { continue };
                    if name.len() != 64
                        || !name.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
                    {
                        continue;
                    }
                    if !name.starts_with(prefix) || &name[2..4] != second {
                        // A name that is not the shard path of its own digest is
                        // not a published object this store can address; report
                        // nothing for it instead of guessing an identity.
                        continue;
                    }
                    let metadata = object
                        .metadata()
                        .map_err(|error| ShenkoError::storage(format!("CAS enumeration: {error}")))?;
                    if !metadata.is_file() {
                        continue;
                    }
                    visit(name, &object)?;
                }
            }
        }
        Ok(())
    }

    /// One directory level in sorted-name order, so a walk over the CAS is
    /// deterministic regardless of the filesystem's readdir order.
    fn sorted_dir(path: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
        let entries = fs::read_dir(path)?;
        let mut entries: Vec<fs::DirEntry> = entries.collect::<std::result::Result<_, _>>()?;
        entries.sort_unstable_by_key(|entry| entry.file_name());
        Ok(entries)
    }

    /// Remove one published object and make the removal durable. Returns
    /// whether the object was present. Only a caller that has proven the
    /// object unreachable may call this; the store itself has no root graph.
    pub fn remove_object(&self, digest: &Digest) -> Result<bool, ShenkoError> {
        let path = self.object_path(digest)?;
        #[cfg(unix)]
        self.synced_links.write().remove(digest);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => {
                return Err(ShenkoError::storage(format!("CAS object removal: {error}")));
            }
        }
        let shard = path.parent().expect("CAS object has a parent");
        for directory in [shard, shard.parent().expect("CAS shard has a parent")] {
            sync_directory(directory).map_err(|error| {
                ShenkoError::storage(format!("CAS object removal sync: {error}"))
            })?;
        }
        Ok(true)
    }
}

/// Make a directory entry change durable. Filesystem journaling alone is not
/// a successful publication barrier. Unsupported platforms must reject the
/// operation rather than report durable CAS/recovery publication without one.
#[cfg(unix)]
pub(crate) fn sync_directory(directory: &Path) -> io::Result<()> {
    let directory = if directory.as_os_str().is_empty() { Path::new(".") } else { directory };
    fs::File::open(directory)?.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn sync_directory(_directory: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported,
        "durable directory synchronization is not supported on this platform"))
}

fn verify_file_with_buffer(
    file: &mut fs::File,
    digest: &Digest,
    expected_bytes: u64,
    buffer: &mut [u8],
) -> io::Result<()> {
    let mut hash = blake3::Hasher::new();
    let mut bytes = 0u64;
    loop {
        let count = match file.read(buffer) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            other => other?,
        };
        if count == 0 { break; }
        hash.update(&buffer[..count]);
        bytes += count as u64;
    }
    if bytes != expected_bytes || digest.0.strip_prefix("blake3:") != Some(hash.finalize().to_hex().as_str()) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "CAS object digest/size mismatch"));
    }
    Ok(())
}

fn verify_file(file: &mut fs::File, digest: &Digest, expected_bytes: u64) -> io::Result<fs::Metadata> {
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.len() != expected_bytes {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "CAS object size/type mismatch"));
    }
    if expected_bytes <= 4096 {
        let mut small = [0u8; 4096];
        verify_file_with_buffer(file, digest, expected_bytes, &mut small)?;
    } else {
        let mut large = [0u8; 64 * 1024];
        verify_file_with_buffer(file, digest, expected_bytes, &mut large)?;
    }
    Ok(metadata)
}

const DIGEST_PREFIX: &[u8] = b"blake3:";
const DIGEST_TEXT_BYTES: usize = DIGEST_PREFIX.len() + 64;

/// Finds many digests in one pass over some bytes: every digest starts with
/// the same prefix, so each occurrence needs a single lookup.
pub(crate) struct DigestSearch {
    prefix: memchr::memmem::Finder<'static>,
    wanted: HashMap<Vec<u8>, Digest>,
}

impl DigestSearch {
    pub(crate) fn new<'a>(wanted: impl IntoIterator<Item = &'a Digest>) -> Self {
        Self {
            prefix: memchr::memmem::Finder::new(DIGEST_PREFIX),
            wanted: wanted.into_iter().map(|digest| (digest.0.as_bytes().to_vec(), digest.clone())).collect(),
        }
    }

    pub(crate) fn find(&self, bytes: &[u8], found: &mut HashSet<Digest>) {
        for start in self.prefix.find_iter(bytes) {
            if let Some(digest) = bytes.get(start..start + DIGEST_TEXT_BYTES)
                .and_then(|text| self.wanted.get(text))
            {
                found.insert(digest.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn synced_link_cache_stays_bounded() {
        let link = SyncedLink { dev: 1, ino: 2, ctime: 3, ctime_nsec: 4 };
        let digest = |n: usize| Digest::blake3(&n.to_le_bytes());
        let mut map = HashMap::new();
        for n in 0..SYNCED_LINKS_CAPACITY {
            remember_synced(&mut map, digest(n), link);
        }
        assert_eq!(map.len(), SYNCED_LINKS_CAPACITY);
        // Refreshing a remembered link keeps the cache; a new one past the
        // bound starts it over instead of growing it.
        remember_synced(&mut map, digest(0), link);
        assert_eq!(map.len(), SYNCED_LINKS_CAPACITY);
        remember_synced(&mut map, digest(SYNCED_LINKS_CAPACITY), link);
        assert_eq!(map.len(), 1);
    }

    #[test]
    fn readmission_verifies_in_place_and_never_repairs() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let bytes = b"executable bytes";
        let digest = Digest::blake3(bytes);
        assert!(!cas.readmit_existing(&digest, bytes.len() as u64)?);
        cas.seal_reader(&mut &bytes[..], "application/octet-stream", "test", "raw", 1)?;
        assert!(cas.readmit_existing(&digest, bytes.len() as u64)?);
        // A damaged object of the same length is refused, not re-admitted
        // and not overwritten from a fresh source.
        let path = cas.object_path(&digest)?;
        let damaged = vec![b'!'; bytes.len()];
        fs::write(&path, &damaged)?;
        let Err(refused) = cas.readmit_existing(&digest, bytes.len() as u64) else {
            anyhow::bail!("a damaged object was re-admitted");
        };
        assert!(format!("{refused:#}").contains("digest/size mismatch"));
        assert_eq!(fs::read(&path)?, damaged);
        Ok(())
    }

    #[test]
    fn digest_matches_streams_cross_chunk_references() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let child = cas.seal_object(b"child", "text/plain", "test", "raw", 1)?.object;
        let prefix = vec![b'x'; 65_500];
        let mut payload = prefix;
        payload.extend_from_slice(serde_json::to_string(&child)?.as_bytes());
        let parent = cas.seal_object(&payload, "application/json", "test", "raw", 1)?.object;
        let mut found = HashSet::new();
        cas.digest_matches(&parent.digest, &DigestSearch::new([&child.digest, &parent.digest]), &mut found)?;
        assert_eq!(found, HashSet::from([child.digest]));
        Ok(())
    }

    #[test]
    fn graph_root_waits_for_children_and_reopens_without_overwrite() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().join("cas");
        let cas = ContentStore::new(base.clone())?;
        let publication = crate::roots::CasWriteLease::acquire(cas.base())?;
        let original = b"original child bytes";
        let existing = cas.seal_object(original, "text/plain", "test", "raw", 1)?.object;
        let existing_path = cas.object_path(&existing.digest)?;

        // Corrupt only this test's owned object, keeping its length unchanged.
        // Dedup must hash it and refuse; it must never repair by overwriting.
        let damaged = vec![b'!'; original.len()];
        fs::write(&existing_path, &damaged)?;
        let refused_root = br#"{"case":"corrupt-child"}"#;
        let refused = cas.seal_graph_root("application/json", "test", "graph", 1, |graph| {
            graph.write_object(original, "text/plain", "test", "raw", 1)?;
            Ok(refused_root.to_vec())
        });
        assert!(format!("{:#}", refused.unwrap_err()).contains("digest/size mismatch"));
        assert_eq!(fs::read(&existing_path)?, damaged);
        assert!(!cas.object_exists(&Digest::blake3(refused_root)));
        let mut repaired = fs::OpenOptions::new().write(true).open(&existing_path)?;
        repaired.write_all(original)?;
        repaired.sync_all()?;
        drop(repaired);

        // Make a required child directory unavailable after its object has
        // been linked, but before finish. A real filesystem error at that
        // barrier must prevent even starting the ordinary root publication.
        let new_child = b"new child bytes";
        let moved = directory.path().join("withheld-shard");
        let mut withheld = None;
        let mut root_digest = None;
        let failed = cas.seal_graph_root("application/json", "test", "graph", 1, |graph| {
            let first = graph.write_object(original, "text/plain", "test", "raw", 1)?;
            let second = graph.write_object(new_child, "text/plain", "test", "raw", 1)?;
            let root = serde_json::to_vec(&serde_json::json!({"children":[first, second]}))?;
            root_digest = Some(Digest::blake3(&root));
            let shard = cas.object_path(&Digest::blake3(new_child))?.parent().unwrap().to_path_buf();
            fs::rename(&shard, &moved)?;
            withheld = Some(shard);
            Ok(root)
        });
        assert!(format!("{:#}", failed.unwrap_err()).contains("CAS graph directory sync"));
        let root_digest = root_digest.unwrap();
        assert!(!cas.object_exists(&root_digest));
        fs::rename(&moved, withheld.unwrap())?;
        assert_eq!(fs::read(&existing_path)?, original);
        for entry in fs::read_dir(&base)? {
            assert!(!entry?.file_name().to_string_lossy().starts_with(".object-"));
        }

        let sealed = cas.seal_graph_root("application/json", "test", "graph", 1, |graph| {
            let first = graph.write_object(original, "text/plain", "test", "raw", 1)?;
            let second = graph.write_object(new_child, "text/plain", "test", "raw", 1)?;
            Ok(serde_json::to_vec(&serde_json::json!({"children":[first, second]}))?)
        })?;
        assert_eq!(sealed.object.digest, root_digest);
        drop(publication);
        drop(cas);

        let reopened = ContentStore::open_existing(base)?;
        let _publication = crate::roots::CasWriteLease::acquire(reopened.base())?;
        let root: serde_json::Value = serde_json::from_slice(&reopened.read_object(&root_digest)?)?;
        let children: Vec<ObjectRef> = serde_json::from_value(root["children"].clone())?;
        assert_eq!(children.len(), 2);
        assert_eq!(children[0], existing);
        assert_eq!(reopened.read_object(&children[0].digest)?, original);
        assert_eq!(reopened.read_object(&children[1].digest)?, new_child);
        Ok(())
    }
}
