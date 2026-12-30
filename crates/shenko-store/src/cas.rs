//! Content-addressed object store.
//! Objects are immutable; locators may change.
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use anyhow::Result;
use parking_lot::{Mutex, RwLock};
use crate::object_references::ReferenceMemo;
use shenko_types::object::{Digest, ObjectRef, SchemaRef, SealedObjectRef};
use shenko_types::error::ShenkoError;

use crate::cas_delta::{self, COMPACT_SUFFIX, Chains, DEPENDENTS_SUFFIX};

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SyncedLink {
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

    /// Whether the file last changed clearly before `time`. The margin covers
    /// the coarse clock that stamps files.
    pub(crate) fn settled_before(&self, time: std::time::SystemTime) -> bool {
        let limit = time.duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as i128;
        i128::from(self.ctime) * 1_000_000_000 + i128::from(self.ctime_nsec) + 20_000_000 < limit
    }
}

/// Retained program files. They are large, so they are never held in memory.
pub(crate) const EXECUTABLE_FAMILY: &str = "native-implementation/native-executable";

/// 按实际文件和解压后的长度计费。差量对象的每层基底共用同一预算。
#[derive(Clone, Copy, Debug)]
pub struct CasReadBudget {
    pub objects: usize,
    pub bytes: u64,
}

pub struct ContentStore {
    base: PathBuf,
    /// Payload bytes this handle's closure/fingerprint read paths have read
    /// (`read_object`, `verified_object_path` and the streaming traversal).
    /// Diagnostics and tests use it to prove a reused fingerprint really
    /// skipped the CAS; GC scans and prefix reads are deliberately not
    /// counted here.
    payload_read_bytes: AtomicU64,
    /// Where the next compact object of each family finds its base.
    chains: Mutex<Chains>,
    /// References of recently walked JSON objects.
    pub(crate) reference_memo: Mutex<ReferenceMemo>,
    /// Predecessor closures this process checked completely.
    pub(crate) predecessor_memo: crate::predecessor_memo::PredecessorMemo,
    /// Directory links whose ancestor directories THIS `ContentStore` already
    /// durably synced (`sync_directory`). Keyed by exact `(dev, ino, ctime)`
    /// so any unlink, replacement, or in-place mutation invalidates the entry;
    /// full disk-byte verification (`verify_file`) ALWAYS runs unconditionally.
    #[cfg(unix)]
    synced_links: RwLock<HashMap<Digest, SyncedLink>>,
    /// Everything that the file system held at this time was durable when this
    /// store opened.
    settled: Option<std::time::SystemTime>,
    /// Shard directories younger than that whose own entry this store synced.
    /// There are at most 256 + 65536 of them.
    synced_shards: RwLock<HashSet<PathBuf>>,
    /// Larger objects this process already verified, by the stored files it
    /// read. A replaced or modified file has another identity.
    #[cfg(unix)]
    verified_objects: RwLock<HashMap<Digest, Arc<VerifiedFiles>>>,
    /// Eager logical-identity dedup memo. Merges a logically-identical object
    /// into the canonical representative already sealed instead of writing a
    /// byte-distinct duplicate that only volatile transfer fields distinguish.
    /// A write-path memo, not a source of truth: a hit re-checks presence and a
    /// lost entry only re-seals once.
    dedup: RwLock<crate::dedup::DedupIndex>,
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

/// Objects up to this size are read again at every check.
#[cfg(unix)]
const VERIFIED_FROM_BYTES: u64 = 64 * 1024;

/// What a verified object was read from: its own file and each base file.
#[cfg(unix)]
struct VerifiedFiles {
    bytes: u64,
    files: Vec<(Digest, SyncedLink)>,
}

/// Provisional child references for one internal graph construction. There is
/// no SealedObjectRef here: only seal_graph_root returns one, after the root and
/// everything it names passed the directory barrier.
pub(super) struct PendingObjectGraph<'a> {
    cas: &'a ContentStore,
    // Every object has two digest shards. The set is bounded by that fixed
    // directory namespace, not by the number of historical objects.
    directories: BTreeSet<PathBuf>,
    #[cfg(unix)]
    pending_synced: Vec<(Digest, SyncedLink)>,
    staged: HashMap<Digest, StagedObject>,
    /// Compact members and the lock under which they were encoded. It is held
    /// until they are durable, so no removal can take a base away before.
    compact: Option<CompactMembers>,
}

struct CompactMembers {
    _forms: fs::File,
    /// What names each member as a dependent of its base. Synced with the
    /// staged bytes, so before the member itself appears.
    dependents: Vec<fs::File>,
    /// The members per family, for the next object to find its base.
    chains: Vec<(String, Encoded, Digest)>,
}

/// The compact form of one object.
struct Encoded {
    position: u32,
    base: Option<Digest>,
    bytes: Vec<u8>,
}

/// Staged files are synced together. On a journaling file system each sync
/// waits for a commit of its own, unless the others wait for the same one.
const STAGED_OBJECTS: usize = 32;

/// A new object that is written, but neither synced nor linked.
struct StagedObject {
    output: fs::File,
    temporary: PathBuf,
    path: PathBuf,
    bytes: u64,
    /// Objects are linked in the order in which they were staged, so one that
    /// names others never appears before them.
    order: usize,
}

impl StagedObject {
    fn write(base: &Path, path: &Path, data: &[u8], order: usize) -> io::Result<Self> {
        let temporary = base.join(format!(".object-{}", shenko_types::ids::EntityId::new()));
        let output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        let mut staged = Self { output, temporary, path: path.to_path_buf(), bytes: data.len() as u64, order };
        staged.output.write_all(data)?;
        Ok(staged)
    }
}

impl Drop for StagedObject {
    // Cleanup owns only a staging file successfully created here.
    fn drop(&mut self) { let _ = fs::remove_file(&self.temporary); }
}

impl<'a> PendingObjectGraph<'a> {
    fn new(cas: &'a ContentStore) -> Self {
        Self {
            cas,
            directories: BTreeSet::new(),
            #[cfg(unix)]
            pending_synced: Vec::new(),
            staged: HashMap::new(),
            compact: None,
        }
    }

    /// Stage one object in the form that `seal_object` would give it.
    /// While the graph lives, this thread must seal nothing outside it.
    fn write_sealed(
        &mut self, data: &[u8], media_type: &str, namespace: &str, codec: &str, codec_major: u32,
    ) -> Result<ObjectRef, ShenkoError> {
        #[cfg(feature = "test-support")]
        crate::test_support::cas_seal_hook(codec);
        let digest = Digest::blake3(data);
        let path = self.cas.object_path(&digest)?;
        if cas_delta::eligible(media_type, data.len()) && !path.exists() {
            self.stage_compact(data, &digest, &path, &format!("{namespace}/{codec}"))
                .map_err(|error| ShenkoError::storage(format!("CAS object sealing: {error}")))?;
            if self.staged.contains_key(&digest) {
                return Ok(ContentStore::object_reference(&path, digest, data.len() as u64,
                    media_type, namespace, codec, codec_major));
            }
        }
        self.write_object(data, media_type, namespace, codec, codec_major)
    }

    /// Leaves nothing staged when the object exists or gains nothing.
    fn stage_compact(&mut self, data: &[u8], digest: &Digest, path: &Path, family: &str) -> io::Result<()> {
        let members = match &mut self.compact {
            Some(members) => members,
            none => none.insert(CompactMembers {
                _forms: self.cas.lock_forms()?, dependents: Vec::new(), chains: Vec::new(),
            }),
        };
        let compact = compact_path(path);
        if compact.exists() || members.chains.iter().any(|(known, ..)| known == family) { return Ok(()); }
        let Some(encoded) = self.cas.encode_compact(data, digest, family)? else { return Ok(()) };
        if let Some(base) = &encoded.base {
            let (dependents, shard) = self.cas.name_dependent(base, digest)?;
            members.dependents.push(dependents);
            if let Some(shard) = shard { members.dependents.push(fs::File::open(shard)?); }
        }
        let staged = StagedObject::write(&self.cas.base, &compact, &encoded.bytes, self.staged.len())?;
        self.staged.insert(digest.clone(), staged);
        members.chains.push((family.to_owned(), encoded, digest.clone()));
        Ok(())
    }

    pub(super) fn write_object(
        &mut self, data: &[u8], media_type: &str, namespace: &str,
        codec_name: &str, codec_major: u32,
    ) -> Result<ObjectRef, ShenkoError> {
        let cas = self.cas;
        let digest = Digest::blake3(data);
        // Eager logical dedup, mirroring `seal_object`: child objects inside a
        // graph build merge into an already-sealed logical representative. Only
        // when a canonicalizer changed the identity; a logical hit must not skip
        // the digest/size verification the content-addressed path performs.
        let logical = crate::dedup::logical_identity(&digest, namespace, codec_name, codec_major,
            media_type, data);
        let dedup_applies = logical != digest;
        if dedup_applies
            && let Some(existing) = cas.dedup_lookup(&logical)
            && cas.verify_object(&existing).is_ok()
        {
            return Ok(existing);
        }
        let path = cas.object_path(&digest)?;
        if !self.staged.contains_key(&digest) {
            let directories = &mut self.directories;
            #[cfg(unix)]
            let pending_synced = &mut self.pending_synced;
            let existing = cas.admit_existing(data, &digest, &path, None, |path, _synced_link| {
                directories.extend(cas.unsettled_directories(path));
                #[cfg(unix)]
                if let Some(link) = _synced_link {
                    pending_synced.push((digest.clone(), link));
                }
                Ok(())
            })?;
            if !existing {
                let staged = StagedObject::write(&cas.base, &path, data, self.staged.len())
                    .map_err(|error| ShenkoError::storage(format!("CAS staging creation: {error}")))?;
                self.staged.insert(digest.clone(), staged);
                if self.staged.len() >= STAGED_OBJECTS {
                    self.link_staged().map_err(|error| ShenkoError::storage(format!("CAS object sealing: {error}")))?;
                }
            }
        }
        let object = ContentStore::object_reference(&path, digest, data.len() as u64,
            media_type, namespace, codec_name, codec_major);
        if dedup_applies {
            cas.dedup_insert(logical, object.clone());
        }
        Ok(object)
    }

    /// Sync the staged bytes together, then link each one: a linked object
    /// always has its bytes on disk.
    fn link_staged(&mut self) -> io::Result<()> {
        let staged = std::mem::take(&mut self.staged);
        let dependents = self.compact.as_mut().map(|members| std::mem::take(&mut members.dependents)).unwrap_or_default();
        sync_together(&staged.values().map(|object| &object.output).chain(&dependents).collect::<Vec<_>>(), std::thread::Builder::new)?;
        let mut staged = staged.into_iter().collect::<Vec<_>>();
        staged.sort_unstable_by_key(|(_, object)| object.order);
        for (digest, object) in staged {
            self.cas.link_temporary(&object.temporary, &object.path, &digest, object.bytes)?;
            self.directories.extend(self.cas.unsettled_directories(&object.path));
            #[cfg(unix)]
            {
                let path = object.path.clone();
                // Removing the staging link changes the ctime this records.
                drop(object);
                self.pending_synced.push((digest, SyncedLink::from_metadata(&fs::metadata(path)?)));
            }
        }
        Ok(())
    }

    fn finish(mut self) -> io::Result<()> {
        self.link_staged()?;
        self.cas.sync_directories(&self.directories)?;
        #[cfg(unix)]
        if !self.pending_synced.is_empty() {
            let mut synced = self.cas.synced_links.write();
            for (digest, link) in self.pending_synced {
                remember_synced(&mut synced, digest, link);
            }
        }
        for (family, encoded, digest) in self.compact.iter().flat_map(|members| &members.chains) {
            self.cas.extend_chain(family, encoded, digest);
        }
        Ok(())
    }
}

/// Sync every file, each on a thread of its own as far as the system has
/// threads to give; this one syncs the rest. Returns after all have ended.
fn sync_together(files: &[&fs::File], worker: impl Fn() -> std::thread::Builder) -> io::Result<()> {
    std::thread::scope(|scope| {
        let mut syncs = Vec::with_capacity(files.len());
        let mut rest = files;
        while let [file, others @ ..] = rest {
            // The last one needs no other thread.
            if others.is_empty() { break; }
            let Ok(sync) = worker().spawn_scoped(scope, || file.sync_all()) else { break };
            syncs.push(sync);
            rest = others;
        }
        let own = rest.iter().try_for_each(|file| file.sync_all());
        syncs.into_iter().map(|sync| sync.join().unwrap_or_else(|_| Err(io::Error::other("CAS sync worker failed"))))
            .fold(own, io::Result::and)
    })
}

impl ContentStore {
    /// Attach to an existing object directory without creating or syncing it.
    /// Used by inspection commands that must not initialize installation state.
    pub fn open_existing(base: PathBuf) -> Result<Self, ShenkoError> {
        if !base.is_dir() {
            return Err(ShenkoError::not_found("CAS directory does not exist"));
        }
        let dedup = RwLock::new(crate::dedup::DedupIndex::new(&base));
        let settled = None;
        Ok(Self {
            base,
            payload_read_bytes: AtomicU64::new(0),
            chains: Mutex::new(Chains::new()),
            reference_memo: Mutex::default(),
            predecessor_memo: Default::default(),
            #[cfg(unix)]
            synced_links: RwLock::new(HashMap::new()),
            settled,
            synced_shards: RwLock::default(),
            #[cfg(unix)]
            verified_objects: RwLock::new(HashMap::new()),
            dedup,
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
        let dedup = RwLock::new(crate::dedup::DedupIndex::new(&base));
        // An earlier process may have died between a link and its sync. One sync
        // here settles all of that; without it, every old object and directory
        // that is met again would wait for the disk on its own.
        let settled = settled_once(&base);
        Ok(Self {
            base,
            payload_read_bytes: AtomicU64::new(0),
            chains: Mutex::new(Chains::new()),
            reference_memo: Mutex::default(),
            predecessor_memo: Default::default(),
            #[cfg(unix)]
            synced_links: RwLock::new(HashMap::new()),
            settled,
            synced_shards: RwLock::default(),
            #[cfg(unix)]
            verified_objects: RwLock::new(HashMap::new()),
            dedup,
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
        self.settled.is_some_and(|settled| link.settled_before(settled))
            || self.synced_links.read().get(digest).copied() == Some(link)
    }

    #[cfg(unix)]
    fn record_synced_link(&self, digest: &Digest, link: SyncedLink) {
        remember_synced(&mut self.synced_links.write(), digest.clone(), link);
    }

    /// The canonical object a logical identity merges into, if already sealed.
    fn dedup_lookup(&self, logical: &Digest) -> Option<ObjectRef> {
        self.dedup.write().get(logical)
    }

    /// Record a new logical-identity mapping for the dedup memo.
    fn dedup_insert(&self, logical: Digest, object: ObjectRef) {
        self.dedup.write().insert(logical, object);
    }

    pub fn seal_object(
        &self,
        data: &[u8],
        media_type: &str,
        namespace: &str,
        codec_name: &str,
        codec_major: u32,
    ) -> Result<SealedObjectRef, ShenkoError> {
        #[cfg(feature = "test-support")]
        crate::test_support::cas_seal_hook(codec_name);
        let digest = Digest::blake3(data);
        // Eager logical dedup: merge a logically-identical object into the
        // canonical representative already sealed, instead of writing a
        // byte-distinct duplicate that only volatile transfer fields separate.
        // Only when a canonicalizer changed the identity; a logical hit must not
        // skip the digest/size verification the content-addressed path performs.
        let logical = crate::dedup::logical_identity(&digest, namespace, codec_name, codec_major,
            media_type, data);
        let dedup_applies = logical != digest;
        if dedup_applies
            && let Some(existing) = self.dedup_lookup(&logical)
            && self.verify_object(&existing).is_ok()
        {
            return Ok(SealedObjectRef {
                object: existing,
                sealed_at: chrono::Utc::now(),
                sealed_commit: shenko_types::commit::CommitRef {
                    ledger_id: shenko_types::ids::EntityId::nil(),
                    seq: shenko_types::ids::LedgerSeq::ZERO,
                },
            });
        }
        let path = self.object_path(&digest)?;
        let family = cas_delta::eligible(media_type, data.len())
            .then(|| format!("{namespace}/{codec_name}"));
        self.write_object_bytes(data, &digest, &path, family.as_deref(), |path, _link| {
            self.sync_object_directories(path)?;
            #[cfg(unix)]
            if let Some(link) = _link {
                self.record_synced_link(&digest, link);
            }
            Ok(())
        })?;

        let object = Self::object_reference(&path, digest, data.len() as u64,
            media_type, namespace, codec_name, codec_major);
        if dedup_applies {
            self.dedup_insert(logical, object.clone());
        }
        Ok(SealedObjectRef {
            object,
            sealed_at: chrono::Utc::now(),
            sealed_commit: shenko_types::commit::CommitRef {
                ledger_id: shenko_types::ids::EntityId::nil(),
                seq: shenko_types::ids::LedgerSeq::ZERO,
            },
        })
    }

    /// The control predecessor builder keeps provisional references inside
    /// this closure. The root reaches the disk together with its children: it is
    /// linked last, and its reference is returned only after the barrier for all
    /// of them. A power loss before that can keep the root without a child, but
    /// then nothing names it. The caller must retain its existing CAS
    /// publication custody; no lease is acquired beneath an enclosing lock.
    pub(super) fn seal_graph_root(
        &self, media_type: &str, namespace: &str, codec_name: &str, codec_major: u32,
        build: impl FnOnce(&mut PendingObjectGraph<'_>) -> Result<Vec<u8>>,
    ) -> Result<SealedObjectRef> {
        let mut graph = PendingObjectGraph::new(self);
        let root = build(&mut graph)?;
        let object = graph.write_sealed(&root, media_type, namespace, codec_name, codec_major)?;
        graph.finish().map_err(|error| ShenkoError::storage(format!("CAS graph publication: {error}")))?;
        Ok(SealedObjectRef {
            object,
            sealed_at: chrono::Utc::now(),
            sealed_commit: shenko_types::commit::CommitRef {
                ledger_id: shenko_types::ids::EntityId::nil(),
                seq: shenko_types::ids::LedgerSeq::ZERO,
            },
        })
    }

    /// Seal a transition and the admission envelope that names it. Both reach
    /// the disk together: the caller holds the installation's writers back.
    pub(crate) fn seal_action(
        &self, codec: &str, codec_major: u32, transition: &[u8],
        envelope: impl FnOnce(&ObjectRef) -> Result<Vec<u8>, ShenkoError>,
    ) -> Result<(ObjectRef, ObjectRef), ShenkoError> {
        let mut graph = PendingObjectGraph::new(self);
        let transition_ref = graph.write_sealed(transition, "application/json", "commit-authority", codec, codec_major)?;
        let payload_ref = graph.write_sealed(&envelope(&transition_ref)?, "application/json", "commit-authority", "commit-admission", 1)?;
        graph.finish().map_err(|error| ShenkoError::storage(format!("CAS action publication: {error}")))?;
        Ok((transition_ref, payload_ref))
    }

    fn write_object_bytes(
        &self, data: &[u8], digest: &Digest, path: &Path, family: Option<&str>,
        #[cfg(unix)] directories: impl FnOnce(&Path, Option<SyncedLink>) -> io::Result<()>,
        #[cfg(not(unix))] directories: impl FnOnce(&Path, Option<()>) -> io::Result<()>,
    ) -> Result<(), ShenkoError> {
        if self.admit_existing(data, digest, path, family, directories)? { return Ok(()); }
        let staged = StagedObject::write(&self.base, path, data, 0)
            .map_err(|error| ShenkoError::storage(format!("CAS staging creation: {error}")))?;
        (|| {
            staged.output.sync_all()?;
            self.link_temporary(&staged.temporary, path, digest, staged.bytes)?;
            self.sync_object_directories(path)
        })().map_err(|error| ShenkoError::storage(format!("CAS object sealing: {error}")))?;
        drop(staged);
        // Record link metadata AFTER removing the staging link so the
        // st_nlink decrement's ctime update is captured on the first
        // deduplicated hit.
        #[cfg(unix)]
        if let Ok(meta) = fs::metadata(path) {
            self.record_synced_link(digest, SyncedLink::from_metadata(&meta));
        }
        Ok(())
    }

    /// Verify an object that is already stored, or store it compactly if its
    /// family is. Returns false when its plain file is still to be written.
    fn admit_existing(
        &self, data: &[u8], digest: &Digest, path: &Path, family: Option<&str>,
        #[cfg(unix)] directories: impl FnOnce(&Path, Option<SyncedLink>) -> io::Result<()>,
        #[cfg(not(unix))] directories: impl FnOnce(&Path, Option<()>) -> io::Result<()>,
    ) -> Result<bool, ShenkoError> {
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
                match self.admit_compact(data, digest, path, family).transpose() {
                    None => return Ok(false),
                    Some(compact) => compact.and_then(|compact| {
                        #[cfg(unix)]
                        {
                            let link = SyncedLink::from_metadata(&fs::metadata(&compact)?);
                            if self.is_link_synced(digest, link) { return Ok(()); }
                            directories(&compact, Some(link))
                        }
                        #[cfg(not(unix))]
                        directories(&compact, None)
                    }),
                }
            }
            Err(error) => Err(error),
        };
        result.map(|()| true).map_err(|error| ShenkoError::storage(format!("CAS object sealing: {error}")))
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

    /// Seal a large stream straight into its compact form, without ever
    /// materializing the plain object next to it.
    ///
    /// The caller states the digest and length it already measured from the
    /// source; the frame is decoded and hashed before it is published, so a
    /// wrong statement can never become an object. What lands on disk is
    /// exactly what sealing plainly and then compacting produces, which is
    /// why a program retained this way costs one compressed file instead of a
    /// plain copy plus the compressed one.
    ///
    /// An object this store already holds in either form is verified in place
    /// and re-admitted: this never writes a second copy of a program.
    pub fn seal_reader_compact<R: Read + Seek>(
        &self,
        reader: &mut R,
        expected: &ObjectRef,
    ) -> Result<SealedObjectRef, ShenkoError> {
        let digest = &expected.digest;
        let bytes = expected.bytes;
        let media_type = expected.media_type.as_str();
        let namespace = expected.store_namespace.as_str();
        let codec_name = expected.codec.name.as_str();
        let codec_major = expected.codec.major;
        let fail = |error: io::Error| ShenkoError::storage(format!("CAS compact sealing: {error}"));
        let path = self.object_path(digest)?;
        let compact = compact_path(&path);
        // No expansion or removal may come between the new and the old form.
        let _forms = self.lock_forms().map_err(fail)?;
        let re_admitted = if path.exists() {
            // An older build sealed this plainly; compaction is a separate,
            // explicit step so this never leaves two forms behind.
            verify_file(&mut open_regular(&path).map_err(fail)?, digest, bytes).map_err(fail)
                .and_then(|_meta| self.sync_object_directories(&path).map_err(fail))
        } else if compact.exists() {
            self.verify_compact(digest, bytes).map_err(fail)
                .and_then(|()| self.sync_object_directories(&compact).map_err(fail))
        } else {
            let parent = path.parent().ok_or_else(|| ShenkoError::storage("CAS object path has no parent"))?;
            fs::create_dir_all(parent).map_err(fail)?;
            let temporary = self.base.join(format!(".object-{}", shenko_types::ids::EntityId::new()));
            let encoded = (|| -> io::Result<()> {
                reader.seek(SeekFrom::Start(0))?;
                let output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
                cas_delta::encode_stream(reader, bytes, &output)?;
                output.sync_all()?;
                // The plain bytes are not kept anywhere else, so prove the
                // frame before it becomes the only copy of this object.
                let mut stored = open_regular(&temporary)?;
                let header = cas_delta::read_header(&mut stored)?;
                let mut hash = blake3::Hasher::new();
                let read = io::copy(&mut cas_delta::decode_stream(stored, &header)?, &mut hash)?;
                if read != bytes || digest.0.strip_prefix("blake3:") != Some(hash.finalize().to_hex().as_str()) {
                    return Err(mismatch());
                }
                fs::rename(&temporary, &compact)?;
                self.sync_object_directories(&compact)
            })();
            if encoded.is_err() { let _ = fs::remove_file(&temporary); }
            encoded.map_err(fail)
        };
        re_admitted?;
        Ok(SealedObjectRef {
            object: Self::object_reference(&path, digest.clone(), bytes,
                media_type, namespace, codec_name, codec_major),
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
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let compact = compact_path(&path);
                if !compact.exists() { return Ok(false); }
                return self.verify_compact(digest, bytes)
                    .and_then(|()| self.sync_object_directories(&compact))
                    .map(|()| true)
                    .map_err(|error| ShenkoError::storage(format!("CAS object re-admission: {error}")));
            }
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
            Err(error) if error.kind() == io::ErrorKind::NotFound => compact_len(&path)
                .map_err(|error| ShenkoError::storage(format!("cas stat {digest}: {error}"))),
            Err(error) => Err(ShenkoError::storage(format!("cas stat {digest}: {error}"))),
        }
    }

    /// The first `limit` bytes of an object, without reading the rest.
    pub fn read_prefix(&self, digest: &Digest, limit: usize) -> Result<Vec<u8>, ShenkoError> {
        self.object_path(digest)?;
        let file = self.open_retained_object(digest)
            .map_err(|e| ShenkoError::not_found(format!("cas read {digest}: {e}")))?;
        let mut prefix = Vec::with_capacity(limit.min(1 << 20));
        file.take(limit as u64)
            .read_to_end(&mut prefix)
            .map_err(|e| ShenkoError::storage(format!("cas read {digest}: {e}")))?;
        Ok(prefix)
    }

    /// 返回 None 表示预算不足。只接受本地 digest，分配与解压前核对长度。
    pub fn read_budgeted(
        &self,
        object: &ObjectRef,
        budget: &mut CasReadBudget,
    ) -> io::Result<Option<Vec<u8>>> {
        self.read_budgeted_frame(&object.digest, Some(object.bytes), budget, 0)
    }

    fn read_budgeted_frame(
        &self,
        digest: &Digest,
        expected: Option<u64>,
        budget: &mut CasReadBudget,
        depth: usize,
    ) -> io::Result<Option<Vec<u8>>> {
        if budget.objects == 0 {
            return Ok(None);
        }
        budget.objects -= 1;
        let path = self.object_path(digest).map_err(io::Error::other)?;
        let (file, header, bytes) = match open_regular(&path) {
            Ok(file) => {
                let bytes = file.metadata()?.len();
                (file, None, bytes)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                let mut file = open_regular(&compact_path(&path))?;
                let header = cas_delta::read_header(&mut file)?;
                let bytes = header.bytes;
                (file, Some(header), bytes)
            }
            Err(e) => return Err(e),
        };
        if expected.is_some_and(|n| n != bytes) {
            return Err(mismatch());
        }
        // decode_to 对损坏的帧多读一字节确认 EOF，预留该字节。
        let charge = bytes.saturating_add(u64::from(header.is_some()));
        if charge > budget.bytes {
            return Ok(None);
        }
        budget.bytes -= charge;
        let mut data = Vec::new();
        if let Some(header) = header {
            let base = if let Some(base) = &header.base {
                if depth >= cas_delta::MAX_DEPTH {
                    return Err(mismatch());
                }
                let Some(base) = self.read_budgeted_frame(base, None, budget, depth + 1)? else {
                    return Ok(None);
                };
                base
            } else {
                Vec::new()
            };
            cas_delta::decode_to(file, &header, &base, &mut data)?;
            budget.bytes += 1;
        } else {
            file.take(bytes).read_to_end(&mut data)?;
        }
        if data.len() as u64 != bytes || Digest::blake3(&data) != *digest {
            return Err(mismatch());
        }
        Ok(Some(data))
    }

    /// Read a candidate without treating transient I/O failures as bad evidence.
    pub fn read_verified_candidate(&self, digest: &Digest, limit: usize) -> Result<Vec<u8>, ShenkoError> {
        self.object_path(digest)?;
        let classify = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
                ShenkoError::conflict(format!("invalid CAS candidate {digest}: {error}"))
            }
            _ => ShenkoError::storage(format!("read CAS candidate {digest}: {error}")),
        };
        let reader = self.open_retained_object(digest).map_err(classify)?;
        if !reader.regular || reader.bytes > limit as u64 {
            return Err(ShenkoError::conflict(format!("invalid CAS candidate size or type: {digest}")));
        }
        let mut bytes = Vec::new();
        reader.take((limit as u64).saturating_add(1)).read_to_end(&mut bytes).map_err(classify)?;
        self.payload_read_bytes.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if bytes.len() > limit || Digest::blake3(&bytes) != *digest {
            return Err(ShenkoError::conflict(format!("CAS candidate digest mismatch: {digest}")));
        }
        Ok(bytes)
    }

    pub fn read_object(&self, digest: &Digest) -> Result<Vec<u8>, ShenkoError> {
        let path = self.object_path(digest)?;
        let bytes = match fs::read(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.load_compact(digest, 0),
            read => read,
        }.map_err(|e| ShenkoError::not_found(format!("cas read {digest}: {e}")))?;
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
        self.object_path(object)?;
        let mut file = self.open_retained_object(object)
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
    pub(crate) fn open_retained_object(&self, digest: &Digest) -> io::Result<ObjectReader> {
        let path = self.object_path(digest).map_err(io::Error::other)?;
        match open_no_follow(&path) {
            Ok(file) => {
                let metadata = file.metadata()?;
                Ok(ObjectReader { bytes: metadata.len(), regular: metadata.is_file(), source: ObjectSource::Plain(file) })
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if let Ok(mut file) = open_regular(&compact_path(&self.object_path(digest).map_err(io::Error::other)?)) {
                    let header = cas_delta::read_header(&mut file)?;
                    if cas_delta::needs_stream(&header) {
                        return Ok(ObjectReader { bytes: header.bytes, regular: true,
                            source: ObjectSource::Stream(Box::new(cas_delta::decode_stream(file, &header)?)) });
                    }
                }
                let data = self.load_compact(digest, 0)?;
                Ok(ObjectReader { bytes: data.len() as u64, regular: true,
                    source: ObjectSource::Compact(io::Cursor::new(data)) })
            }
            Err(error) => Err(error),
        }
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
            let mut file = match open_no_follow(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let data = self.load_compact(object, 0)?;
                    if data.len() as u64 != object_bytes { return Err(mismatch()); }
                    let range = data[offset as usize..][..bytes].to_vec();
                    if Digest::blake3(&range) != *range_digest { return Err(mismatch()); }
                    return Ok(range);
                }
                opened => opened?,
            };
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
        let mut file = match fs::File::open(&path) {
            // The caller needs a real file with these bytes.
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.expand_compact(&object.digest, &path)
                .and_then(|()| fs::File::open(&path)),
            opened => opened,
        }.map_err(|error| ShenkoError::storage(format!("CAS object open: {error}")))?;
        verify_file(&mut file, &object.digest, object.bytes)
            .map_err(|error| ShenkoError::storage(format!("CAS object verification: {error}")))?;
        // `verify_file` proves it read exactly `object.bytes`; count them.
        self.payload_read_bytes.fetch_add(object.bytes, Ordering::Relaxed);
        Ok(path)
    }

    /// Prove this store holds exactly the referenced bytes, for callers that
    /// need no file. A compact object stays compact.
    pub fn verify_object(&self, object: &ObjectRef) -> Result<(), ShenkoError> {
        let path = self.object_path(&object.digest)?;
        match fs::File::open(&path) {
            Ok(mut file) => verify_file(&mut file, &object.digest, object.bytes).map(|_| ()),
            Err(error) if error.kind() == io::ErrorKind::NotFound =>
                self.verify_compact(&object.digest, object.bytes),
            Err(error) => Err(error),
        }.map_err(|error| ShenkoError::storage(format!("CAS object verification: {error}")))?;
        self.payload_read_bytes.fetch_add(object.bytes, Ordering::Relaxed);
        Ok(())
    }

    /// Run `verify` unless this process already verified these bytes and every
    /// stored file they come from is still the same one. Every admission walks
    /// the installed executables and the input plans of earlier steps; reading
    /// an unchanged file again only decodes the page cache. `reread` asks for
    /// the bytes in any case. Small objects cost as little as the lookup.
    pub(crate) fn verify_once(&self, object: &ObjectRef, reread: bool, verify: impl FnOnce() -> bool) -> bool {
        #[cfg(unix)]
        if object.bytes > VERIFIED_FROM_BYTES {
            if !reread && let Some(known) = self.verified_objects.read().get(&object.digest).cloned() {
                let unchanged = known.files.iter()
                    .all(|(digest, file)| self.stored_identity(digest).as_ref() == Some(file));
                if known.bytes == object.bytes && unchanged { return true; }
            }
            let Some(files) = self.stored_files(&object.digest) else { return verify(); };
            let valid = verify();
            if valid && self.stored_files(&object.digest).as_ref() == Some(&files) {
                let mut verified = self.verified_objects.write();
                if verified.len() >= SYNCED_LINKS_CAPACITY { verified.clear(); }
                verified.insert(object.digest.clone(), Arc::new(VerifiedFiles { bytes: object.bytes, files }));
            }
            return valid;
        }
        verify()
    }

    /// The files that hold this object now: its own, and for a compact object
    /// each base it is decoded from. `None` when one of them is gone.
    #[cfg(unix)]
    pub(crate) fn stored_files(&self, digest: &Digest) -> Option<Vec<(Digest, SyncedLink)>> {
        let mut files = Vec::new();
        let mut next = Some(digest.clone());
        while let Some(digest) = next.take() {
            if files.len() > cas_delta::MAX_DEPTH { return None; }
            let path = self.object_path(&digest).ok()?;
            if fs::symlink_metadata(&path).is_err() {
                next = cas_delta::read_header(&mut open_regular(&compact_path(&path)).ok()?).ok()?.base;
            }
            let file = self.stored_identity(&digest)?;
            files.push((digest, file));
        }
        Some(files)
    }

    #[cfg(unix)]
    pub(crate) fn stored_identity(&self, digest: &Digest) -> Option<SyncedLink> {
        let path = self.object_path(digest).ok()?;
        let metadata = fs::symlink_metadata(&path).or_else(|_| fs::symlink_metadata(compact_path(&path))).ok()?;
        metadata.is_file().then(|| SyncedLink::from_metadata(&metadata))
    }

    /// Read the files that store this object as they are, without decoding.
    pub(crate) fn read_stored_files(&self, digest: &Digest, cancelled: &dyn Fn() -> bool) -> io::Result<()> {
        let mut next = Some(digest.clone());
        for _ in 0..=cas_delta::MAX_DEPTH {
            let Some(digest) = next.take() else { break };
            let path = self.object_path(&digest).map_err(io::Error::other)?;
            let file = match open_regular(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut file = open_regular(&compact_path(&path))?;
                    next = cas_delta::read_header(&mut file)?.base;
                    file
                }
                opened => opened?,
            };
            io::copy(&mut crate::history_read_ahead::Stoppable { file, cancelled }, &mut io::sink())?;
        }
        Ok(())
    }

    fn verify_compact(&self, digest: &Digest, bytes: u64) -> io::Result<()> {
        if self.decode_compact(digest, 0, &mut io::sink())? == bytes { Ok(()) } else { Err(mismatch()) }
    }

    /// Give an object that is stored plainly its compact form, and return the
    /// new size. `None` means it stays plain: compact already, gone, or not
    /// worth it. The caller holds this store's publication lease.
    pub(crate) fn compact_stored(&self, digest: &Digest, family: &str) -> io::Result<Option<u64>> {
        let path = self.object_path(digest).map_err(io::Error::other)?;
        let compact = compact_path(&path);
        // No expansion or removal may come between the new and the old form.
        let _forms = self.lock_forms()?;
        let mut file = match open_regular(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            opened => opened?,
        };
        let bytes = file.metadata()?.len();
        if family == EXECUTABLE_FAMILY {
            verify_file(&mut file, digest, bytes)?;
            file.seek(SeekFrom::Start(0))?;
            let temporary = self.base.join(format!(".object-{}", shenko_types::ids::EntityId::new()));
            let result = (|| {
                let output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
                cas_delta::encode_stream(&mut file, bytes, &output)?;
                output.sync_all()?;
                fs::rename(&temporary, &compact)?;
                self.sync_object_directories(&compact)
            })();
            if result.is_err() { let _ = fs::remove_file(&temporary); }
            result?;
            // Readers prefer the plain file while it exists; check the other.
            let mut stored = open_regular(&compact)?;
            let header = cas_delta::read_header(&mut stored)?;
            let mut hash = blake3::Hasher::new();
            let read = io::copy(&mut cas_delta::decode_stream(stored, &header)?, &mut hash)?;
            if read != bytes || digest.0.strip_prefix("blake3:") != Some(hash.finalize().to_hex().as_str()) {
                fs::remove_file(&compact)?;
                return Err(mismatch());
            }
        } else {
            if !cas_delta::eligible("application/json", usize::try_from(bytes).unwrap_or(usize::MAX)) { return Ok(None); }
            let mut data = Vec::with_capacity(bytes as usize);
            file.read_to_end(&mut data)?;
            if Digest::blake3(&data) != *digest { return Err(mismatch()); }
            if self.admit_compact_locked(&data, digest, &path, family)?.is_none() { return Ok(None); }
        }
        fs::remove_file(&path)?;
        Ok(Some(fs::metadata(&compact)?.len()))
    }

    /// Unlink one plain object without a directory sync: a crash can only
    /// bring back a file that the caller's next pass removes again.
    pub(crate) fn unlink_plain(&self, digest: &Digest) -> Result<(), ShenkoError> {
        match fs::remove_file(self.object_path(digest)?) {
            Err(error) if error.kind() != io::ErrorKind::NotFound =>
                Err(ShenkoError::storage(format!("CAS unlink: {error}"))),
            _ => Ok(()),
        }
    }

    /// Keep the program file just retained in compact form.
    pub fn compact_executable(&self, digest: &Digest) -> Result<(), ShenkoError> {
        self.compact_stored(digest, EXECUTABLE_FAMILY).map(|_| ())
            .map_err(|error| ShenkoError::storage(format!("CAS executable compaction: {error}")))
    }

    /// Visit published objects stored as plain files. The visitor returns
    /// whether to go on; the result tells whether the walk finished.
    pub(crate) fn for_each_plain_object(
        &self, mut visit: impl FnMut(Digest, &Path, &fs::Metadata) -> io::Result<bool>,
    ) -> Result<bool, ShenkoError> {
        let mut going = true;
        self.for_each_object_file(|name, entry| {
            if !going || entry.file_name().len() != name.len() { return Ok(()); }
            going = entry.metadata().and_then(|metadata|
                visit(Digest(format!("blake3:{name}")), &entry.path(), &metadata))
                .or_else(|error| if error.kind() == io::ErrorKind::NotFound { Ok(true) } else { Err(error) })
                .map_err(|error| ShenkoError::storage(format!("CAS upkeep: {error}")))?;
            Ok(())
        })?;
        Ok(going)
    }

    /// The original bytes of a compact object, verified against its digest.
    fn load_compact(&self, digest: &Digest, depth: usize) -> io::Result<Vec<u8>> {
        let mut data = Vec::new();
        self.decode_compact(digest, depth, &mut data)?;
        Ok(data)
    }

    /// Write a compact object's original bytes to `output` and return their
    /// number. An error means that what was written must not be used. Only the
    /// base is held in memory: its own base is gone before decoding starts, so
    /// the need does not grow with the length of the chain.
    fn decode_compact(&self, digest: &Digest, depth: usize, output: &mut dyn Write) -> io::Result<u64> {
        let path = self.object_path(digest).map_err(io::Error::other)?;
        let mut output = HashingWriter { output, hasher: blake3::Hasher::new() };
        let mut file = match open_regular(&compact_path(&path)) {
            // A concurrent expansion replaces the compact file with a plain one.
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let bytes = io::copy(&mut open_regular(&path)?, &mut output)?;
                return if output.digest() == *digest { Ok(bytes) } else { Err(mismatch()) };
            }
            opened => opened?,
        };
        let header = cas_delta::read_header(&mut file)?;
        let base = match &header.base {
            Some(_) if depth >= cas_delta::MAX_DEPTH =>
                return Err(io::Error::new(io::ErrorKind::InvalidData, "compact CAS chain is too deep")),
            // Its base being gone is damage, never an absent object.
            Some(base) => match self.load_base(base, depth + 1) {
                Ok(data) => data,
                // Removing a base first gives this object a frame of its own.
                Err(_) if open_regular(&compact_path(&path)).and_then(|mut file| cas_delta::read_header(&mut file))
                    .map_or(true, |current| current.base != header.base) => return self.decode_compact(digest, depth + 1, output.output),
                Err(error) => return Err(io::Error::new(io::ErrorKind::InvalidData,
                    format!("compact CAS base {base}: {error}"))),
            },
            None => Vec::new(),
        };
        // A frame is only kept when it is smaller than its object.
        if file.metadata()?.len() > header.bytes.saturating_add(cas_delta::HEADER_BYTES as u64) { return Err(mismatch()); }
        cas_delta::decode_to(file, &header, &base, &mut output)?;
        if output.digest() == *digest { Ok(header.bytes) } else { Err(mismatch()) }
    }

    fn load_base(&self, digest: &Digest, depth: usize) -> io::Result<Vec<u8>> {
        let plain = self.object_path(digest).map_err(io::Error::other)?;
        match open_regular(&plain).and_then(|file| {
            let mut data = Vec::new();
            file.take(cas_delta::MAX_BYTES as u64 + 1).read_to_end(&mut data)?;
            Ok(data)
        }) {
            Ok(data) if Digest::blake3(&data) == *digest => Ok(data),
            Ok(_) => Err(mismatch()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.load_compact(digest, depth),
            Err(error) => Err(error),
        }
    }

    /// Hold `data` in compact form. Returns its path when this store already
    /// held it that way or just stored it, and `None` when it stays plain.
    fn admit_compact(&self, data: &[u8], digest: &Digest, path: &Path, family: Option<&str>) -> io::Result<Option<PathBuf>> {
        let compact = compact_path(path);
        if compact.exists() {
            return if self.load_compact(digest, 0)? == data { Ok(Some(compact)) } else { Err(mismatch()) };
        }
        let Some(family) = family else { return Ok(None) };
        // From choosing the base to publishing the object, no removal may
        // take the base away.
        let _forms = self.lock_forms()?;
        self.admit_compact_locked(data, digest, path, family)
    }

    fn admit_compact_locked(&self, data: &[u8], digest: &Digest, path: &Path, family: &str) -> io::Result<Option<PathBuf>> {
        let compact = compact_path(path);
        if compact.exists() {
            return if self.load_compact(digest, 0)? == data { Ok(Some(compact)) } else { Err(mismatch()) };
        }
        let Some(encoded) = self.encode_compact(data, digest, family)? else { return Ok(None) };
        self.publish_compact(digest, &compact, &encoded.bytes, encoded.base.as_ref())?;
        self.extend_chain(family, &encoded, digest);
        Ok(Some(compact))
    }

    /// `None` when the compact form would gain nothing. The caller holds the
    /// forms lock.
    fn encode_compact(&self, data: &[u8], digest: &Digest, family: &str) -> io::Result<Option<Encoded>> {
        let (position, base) = {
            let mut chains = self.chains.lock();
            let chain = chains.entry(family.to_owned()).or_insert_with(|| self.read_chain(family));
            (chain.position(), chain.base().cloned())
        };
        // A base that cannot be read only costs a new start of the chain.
        let base = base.filter(|base| base != digest)
            .and_then(|base| Some((self.load_base(&base, 0).ok()?, base)));
        let mut encoded = cas_delta::encode(data, base.as_ref().map(|(bytes, base)| (base, bytes.as_slice())))?;
        let mut base = base.map(|(_, base)| base);
        // The text changed so much that following objects should not look
        // back past this one.
        if base.is_some() && encoded.as_ref().is_none_or(|encoded| encoded.len() > data.len() / 8) {
            let alone = cas_delta::encode(data, None)?;
            let delta = encoded.as_ref().map_or(usize::MAX, Vec::len);
            if alone.as_ref().is_some_and(|alone| alone.len() <= delta.saturating_add(delta / 4)) {
                encoded = alone;
                base = None;
            }
        }
        Ok(encoded.map(|bytes| Encoded { position, base, bytes }))
    }

    /// Let the next object of the family find this durable one.
    fn extend_chain(&self, family: &str, encoded: &Encoded, digest: &Digest) {
        let chain = {
            let mut chains = self.chains.lock();
            let chain = chains.entry(family.to_owned()).or_default();
            chain.push(encoded.position, encoded.base.as_ref(), digest);
            chain.clone()
        };
        self.write_chain(family, &chain);
    }

    /// Name `digest` as encoded against `base`, not yet durably. Also returns
    /// the shard to sync when the list is new.
    fn name_dependent(&self, base: &Digest, digest: &Digest) -> io::Result<(fs::File, Option<PathBuf>)> {
        let dependents = suffixed(&self.object_path(base).map_err(io::Error::other)?, DEPENDENTS_SUFFIX);
        let created = !dependents.exists();
        let mut file = no_follow(fs::OpenOptions::new().create(true).append(true)).open(&dependents)?;
        if !file.metadata()?.is_file() { return Err(mismatch()); }
        // A crash can leave half a line; never continue it.
        file.write_all(format!("\n{}\n", digest.0).as_bytes())?;
        Ok((file, if created { Some(shard_of(&dependents)?.to_owned()) } else { None }))
    }

    /// Serialize everything that changes which files an object consists of:
    /// compact publication with its dependency, expansion and removal. The
    /// lock is a file because several stores and processes can share a root.
    fn lock_forms(&self) -> io::Result<fs::File> {
        let file = fs::OpenOptions::new().create(true).truncate(false).write(true).open(self.base.join(".forms-lock"))?;
        file.lock()?;
        Ok(file)
    }

    /// Make one compact file durable. The caller holds the forms lock. Its dependency is recorded first, so a
    /// removal of the base can always find it.
    fn publish_compact(&self, digest: &Digest, compact: &Path, encoded: &[u8], base: Option<&Digest>) -> io::Result<()> {
        if let Some(base) = base {
            let (file, shard) = self.name_dependent(base, digest)?;
            file.sync_data()?;
            if let Some(shard) = shard { sync_directory(&shard)?; }
        }
        self.publish_file(compact, encoded)?;
        #[cfg(unix)]
        self.record_synced_link(digest, SyncedLink::from_metadata(&fs::metadata(compact)?));
        Ok(())
    }

    fn publish_file(&self, destination: &Path, data: &[u8]) -> io::Result<()> {
        let temporary = self.base.join(format!(".object-{}", shenko_types::ids::EntityId::new()));
        let mut output = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
        let result = (|| {
            output.write_all(data)?;
            output.sync_all()?;
            fs::create_dir_all(shard_of(destination)?)?;
            fs::rename(&temporary, destination)?;
            self.sync_object_directories(destination)
        })();
        if result.is_err() { let _ = fs::remove_file(&temporary); }
        result
    }

    /// Give a compact object its plain file back. Dependents keep working:
    /// a base is read from either form.
    fn expand_compact(&self, digest: &Digest, path: &Path) -> io::Result<()> {
        let _forms = self.lock_forms()?;
        self.expand_locked(digest, path)
    }

    fn expand_locked(&self, digest: &Digest, path: &Path) -> io::Result<()> {
        let data = self.load_compact(digest, 0)?;
        self.publish_file(path, &data)?;
        match fs::remove_file(compact_path(path)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    /// Before an object goes, objects encoded against it get their own frame.
    fn release_dependents(&self, digest: &Digest, path: &Path) -> io::Result<()> {
        let list = suffixed(path, DEPENDENTS_SUFFIX);
        let text = match open_regular(&list).and_then(io::read_to_string) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            read => read?,
        };
        for dependent in text.lines().map(|line| Digest(line.to_owned())) {
            let Ok(target) = self.object_path(&dependent) else { continue };
            let compact = compact_path(&target);
            let header = match open_regular(&compact) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                opened => cas_delta::read_header(&mut opened?)?,
            };
            if header.base.as_ref() != Some(digest) { continue; }
            let data = self.load_compact(&dependent, 0)?;
            match cas_delta::encode(&data, None)? {
                Some(encoded) => self.publish_compact(&dependent, &compact, &encoded, None)?,
                None => self.expand_locked(&dependent, &target)?,
            }
        }
        fs::remove_file(&list)
    }

    fn chain_path(&self, family: &str) -> PathBuf {
        self.base.join(format!(".chain-{}", &blake3::hash(family.as_bytes()).to_hex()[..16]))
    }

    /// The chain position survives restarts as a hint. Losing it, or finding
    /// an unusable one, only starts a new chain.
    fn read_chain(&self, family: &str) -> cas_delta::Chain {
        fs::read(self.chain_path(family)).ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
    }

    fn write_chain(&self, family: &str, chain: &cas_delta::Chain) {
        let path = self.chain_path(family);
        let temporary = self.base.join(format!(".chain-{}.next", shenko_types::ids::EntityId::new()));
        let written = serde_json::to_vec(chain).map_err(io::Error::other)
            .and_then(|bytes| fs::write(&temporary, bytes))
            .and_then(|()| fs::rename(&temporary, &path));
        if let Err(error) = written {
            let _ = fs::remove_file(&temporary);
            tracing::debug!(%error, "compact object chain hint not saved");
        }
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

    /// The directories to sync before a new link at `path` is durable: its own,
    /// and above it each one whose entry for the next is not durable yet.
    /// Another writer may have just created a shard, so finding it is not enough.
    fn unsettled_directories(&self, path: &Path) -> Vec<PathBuf> {
        let mut unsettled = Vec::new();
        for directory in path.ancestors().skip(1) {
            unsettled.push(directory.to_path_buf());
            if directory == self.base || self.synced_shards.read().contains(directory) { break; }
            let created = fs::metadata(directory).and_then(|metadata| metadata.created());
            if let (Some(settled), Ok(created)) = (self.settled, created)
                && created + std::time::Duration::from_millis(20) < settled { break; }
        }
        unsettled
    }

    /// Sync these directories together: apart, each would wait for a commit of
    /// the file system of its own. Nothing names the objects in them before all
    /// have ended.
    fn sync_directories<'a>(&self, directories: impl IntoIterator<Item = &'a PathBuf>) -> io::Result<()> {
        let directories: Vec<&PathBuf> = directories.into_iter().collect();
        for part in directories.chunks(STAGED_OBJECTS) {
            let open = part.iter().map(fs::File::open).collect::<io::Result<Vec<_>>>()?;
            sync_together(&open.iter().collect::<Vec<_>>(), std::thread::Builder::new)?;
        }
        // An entry is durable once the directory that holds it is.
        let synced: HashSet<&PathBuf> = directories.iter().copied().collect();
        let mut shards = self.synced_shards.write();
        for directory in &directories {
            if directory.parent().is_some_and(|parent| synced.contains(&parent.to_path_buf())) {
                shards.insert((*directory).clone());
            }
        }
        Ok(())
    }

    fn sync_object_directories(&self, path: &Path) -> io::Result<()> {
        self.sync_directories(&self.unsettled_directories(path))
    }

    pub fn object_exists(&self, digest: &Digest) -> bool {
        self.object_path(digest).is_ok_and(|path| path.exists() || compact_path(&path).exists())
    }

    pub fn object_size(&self, digest: &Digest) -> Option<u64> {
        let path = self.object_path(digest).ok()?;
        fs::metadata(&path).ok().map(|m| m.len()).or_else(|| compact_len(&path).ok().flatten())
    }

    /// When this store last wrote the object's file, in whichever form.
    pub fn object_modified(&self, digest: &Digest) -> Option<std::time::SystemTime> {
        let path = self.object_path(digest).ok()?;
        fs::metadata(&path).or_else(|_| fs::metadata(compact_path(&path))).ok()?.modified().ok()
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
                    let name = name.strip_suffix(COMPACT_SUFFIX).unwrap_or(name);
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
        let _forms = self.lock_forms()
            .map_err(|error| ShenkoError::storage(format!("CAS object removal lock: {error}")))?;
        self.release_dependents(digest, &path)
            .map_err(|error| ShenkoError::storage(format!("CAS object removal: {error}")))?;
        let mut removed = false;
        for form in [&path, &compact_path(&path)] {
            match fs::remove_file(form) {
                Ok(()) => removed = true,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(ShenkoError::storage(format!("CAS object removal: {error}")));
                }
            }
        }
        if !removed { return Ok(false); }
        let shard = path.parent().expect("CAS object has a parent");
        for directory in [shard, shard.parent().expect("CAS shard has a parent")] {
            sync_directory(directory).map_err(|error| {
                ShenkoError::storage(format!("CAS object removal sync: {error}"))
            })?;
        }
        Ok(true)
    }
}

/// One object's original bytes, whatever form they are stored in.
pub(crate) struct ObjectReader {
    pub(crate) bytes: u64,
    pub(crate) regular: bool,
    source: ObjectSource,
}

enum ObjectSource {
    Plain(fs::File),
    Compact(io::Cursor<Vec<u8>>),
    Stream(Box<cas_delta::StreamDecoder>),
}

impl Read for ObjectReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &mut self.source {
            ObjectSource::Plain(file) => file.read(buf),
            ObjectSource::Compact(data) => data.read(buf),
            ObjectSource::Stream(decoder) => decoder.read(buf),
        }
    }
}

fn suffixed(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn shard_of(path: &Path) -> io::Result<&Path> {
    path.parent().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "CAS object has no directory"))
}

/// Never follow a link out of the store or wait for a pipe's writer.
fn open_no_follow(path: &Path) -> io::Result<fs::File> {
    no_follow(fs::OpenOptions::new().read(true)).open(path)
}

fn no_follow(options: &mut fs::OpenOptions) -> &mut fs::OpenOptions {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options
}

struct HashingWriter<'a> {
    output: &'a mut dyn Write,
    hasher: blake3::Hasher,
}

impl HashingWriter<'_> {
    fn digest(&self) -> Digest { Digest(format!("blake3:{}", self.hasher.finalize().to_hex())) }
}

impl Write for HashingWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.output.write_all(bytes)?;
        self.hasher.update(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> { self.output.flush() }
}

fn open_regular(path: &Path) -> io::Result<fs::File> {
    let file = open_no_follow(path)?;
    if file.metadata()?.is_file() { Ok(file) } else {
        Err(io::Error::new(io::ErrorKind::InvalidData, "CAS object is not a regular file"))
    }
}

fn compact_path(path: &Path) -> PathBuf { suffixed(path, COMPACT_SUFFIX) }

/// The logical length a compact file declares, or `None` without one.
fn compact_len(path: &Path) -> io::Result<Option<u64>> {
    match open_regular(&compact_path(path)) {
        Ok(mut file) => Ok(Some(cas_delta::read_header(&mut file)?.bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn mismatch() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "CAS object digest/size mismatch")
}

/// Make everything that the file system of `directory` holds durable at once.
/// False where that cannot be done or proven.
#[cfg(target_os = "linux")]
fn sync_file_system(directory: &Path) -> bool {
    use std::os::fd::AsRawFd;
    // Safety: the descriptor is open for the whole call.
    fs::File::open(directory).is_ok_and(|directory| unsafe { libc::syncfs(directory.as_raw_fd()) } == 0)
}

#[cfg(not(target_os = "linux"))]
fn sync_file_system(_directory: &Path) -> bool { false }

/// When everything in the file system of `base` was last made durable by this
/// process. Once is enough: this process syncs what it writes later itself.
/// Several parts of a runtime open the same store again and again.
fn settled_once(base: &Path) -> Option<std::time::SystemTime> {
    static SETTLED: Mutex<BTreeMap<PathBuf, std::time::SystemTime>> = Mutex::new(BTreeMap::new());
    let base = fs::canonicalize(base).ok()?;
    let mut settled = SETTLED.lock();
    if let Some(time) = settled.get(&base) { return Some(*time); }
    let time = settle(&base)?;
    settled.insert(base, time);
    Some(time)
}

fn settle(base: &Path) -> Option<std::time::SystemTime> {
    let started = std::time::SystemTime::now();
    sync_file_system(base).then_some(started)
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

    fn program_ref(digest: &Digest, bytes: u64) -> ObjectRef {
        ContentStore::object_reference(
            std::path::Path::new(""),
            digest.clone(),
            bytes,
            "application/octet-stream",
            "native-implementation",
            "native-executable",
            1,
        )
    }

    /// The program an installation retains: large and compressible, so a
    /// frame is always worth keeping.
    fn program_bytes(marker: u8) -> Vec<u8> {
        let mut bytes = vec![marker; 4 << 20];
        bytes[..4].copy_from_slice(b"\x7fELF");
        bytes
    }

    #[test]
    fn a_stream_sealed_compactly_never_materializes_its_plain_form() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let bytes = program_bytes(b's');
        let digest = Digest::blake3(&bytes);
        let mut source = std::io::Cursor::new(bytes.clone());
        let object = cas.seal_reader_compact(&mut source, &program_ref(&digest, bytes.len() as u64))?.object;
        let path = cas.object_path(&digest)?;
        assert!(!path.exists(), "the plain form of the program was materialized");
        assert!(compact_path(&path).exists());
        assert_eq!((object.digest.clone(), object.bytes), (digest.clone(), bytes.len() as u64));
        assert_eq!(cas.read_object(&digest)?, bytes);
        assert_eq!(cas.object_len(&digest)?, Some(bytes.len() as u64));
        assert!(cas.readmit_existing(&digest, bytes.len() as u64)?);
        // Sealing the same object again re-admits the frame in place instead
        // of writing a second copy of the program.
        let mut again = std::io::Cursor::new(bytes.clone());
        cas.seal_reader_compact(&mut again, &program_ref(&digest, bytes.len() as u64))?;
        assert!(!path.exists());
        assert_eq!(cas.read_object(&digest)?, bytes);
        Ok(())
    }

    #[test]
    fn a_wrongly_stated_stream_never_becomes_an_object() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let bytes = program_bytes(b's');
        let wrong = Digest::blake3(b"some other program");
        let mut source = std::io::Cursor::new(bytes.clone());
        assert!(cas.seal_reader_compact(&mut source, &program_ref(&wrong, bytes.len() as u64)).is_err());
        assert!(!cas.object_exists(&wrong));
        // A wrong length is refused before anything is published too.
        let digest = Digest::blake3(&bytes);
        let mut source = std::io::Cursor::new(bytes.clone());
        assert!(cas.seal_reader_compact(&mut source, &program_ref(&digest, bytes.len() as u64 - 1)).is_err());
        assert!(!cas.object_exists(&digest));
        Ok(())
    }

    /// An installation directory written by a build before this one holds the
    /// program as a plain object. Upgrading must read it, keep it, and still
    /// compact it exactly once.
    #[test]
    fn a_program_sealed_plainly_by_an_older_build_is_re_admitted_and_compacted_once() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let bytes = program_bytes(b'p');
        let digest = Digest::blake3(&bytes);
        cas.seal_reader(&mut &bytes[..], "application/octet-stream",
            "native-implementation", "native-executable", 1)?;
        let path = cas.object_path(&digest)?;
        assert!(path.exists());
        // The new sealing path finds the existing object, verifies it in place
        // and writes no second copy of the program.
        let mut source = std::io::Cursor::new(bytes.clone());
        cas.seal_reader_compact(&mut source, &program_ref(&digest, bytes.len() as u64))?;
        assert!(path.exists());
        assert!(!compact_path(&path).exists());
        assert_eq!(cas.read_object(&digest)?, bytes);
        // The upgrade step compacts it, and a second pass changes nothing.
        cas.compact_executable(&digest)?;
        assert!(!path.exists());
        assert!(compact_path(&path).exists());
        cas.compact_executable(&digest)?;
        assert!(!path.exists());
        assert_eq!(cas.read_object(&digest)?, bytes);
        assert!(cas.readmit_existing(&digest, bytes.len() as u64)?);
        Ok(())
    }

    /// A plan-shaped object: a long shared history plus what step `n` added.
    fn plan(n: usize) -> Vec<u8> {
        let messages: Vec<String> = (0..400 + n).map(|i|
            format!("message {i} {}", Digest::blake3(&i.to_le_bytes()).0.repeat(6))).collect();
        serde_json::to_vec(&serde_json::json!({"step_no": n, "messages": messages})).unwrap()
    }

    fn seal_plan(cas: &ContentStore, n: usize) -> Result<ObjectRef> {
        Ok(cas.seal_object(&plan(n), "application/json", "input_plans", "subject_step_input", 18)?.object)
    }

    #[cfg(unix)]
    #[test]
    fn an_unchanged_large_artifact_is_read_once_and_a_damaged_one_is_refused() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let mut bytes = vec![0u8; cas_delta::MAX_BYTES + 1];
        bytes[..4].copy_from_slice(b"\x7fELF");
        let object = cas.seal_object(&bytes, "application/octet-stream", "native-implementation", "native-executable", 1)?.object;
        let closure = || crate::roots::object_closure(&cas, vec![object.clone()]).missing.len();
        // A new form is another file and is read again, each form once.
        assert_eq!((closure(), closure()), (0, 0));
        assert_eq!(cas.payload_read_bytes(), object.bytes);
        cas.compact_executable(&object.digest)?;
        assert_eq!((closure(), closure()), (0, 0));
        assert_eq!(cas.payload_read_bytes(), 2 * object.bytes);
        let stored = compact_path(&cas.object_path(&object.digest)?);
        let mut damaged = fs::read(&stored)?;
        *damaged.last_mut().unwrap() ^= 1;
        fs::write(&stored, damaged)?;
        assert_eq!(closure(), 1);
        Ok(())
    }

    #[test]
    fn successive_plans_store_only_what_changed_and_read_back_whole() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().join("cas");
        let mut cas = ContentStore::new(base.clone())?;
        let mut sealed = Vec::new();
        for n in 0..70 {
            // The chain continues in a later process.
            if n == 20 { cas = ContentStore::new(base.clone())?; }
            sealed.push(seal_plan(&cas, n)?);
        }
        let (mut stored, mut logical, mut plain) = (0, 0, 0);
        for (n, object) in sealed.iter().enumerate() {
            let bytes = plan(n);
            let path = cas.object_path(&object.digest)?;
            plain += usize::from(path.exists());
            stored += fs::metadata(compact_path(&path))?.len();
            logical += bytes.len() as u64;
            assert_eq!(cas.read_object(&object.digest)?, bytes);
            assert_eq!(cas.object_len(&object.digest)?, Some(bytes.len() as u64));
            assert_eq!(cas.object_size(&object.digest), Some(bytes.len() as u64));
            assert_eq!(cas.read_prefix(&object.digest, 32)?, bytes[..32]);
            cas.verify_object(object)?;
        }
        // 帧自身能放下、基底放不下时必须在解压前停止，不能只对末帧计费。
        let mut budget = CasReadBudget {
            objects: 160,
            bytes: sealed[1].bytes + 1,
        };
        assert!(cas.read_budgeted(&sealed[1], &mut budget)?.is_none());
        assert_eq!(budget.bytes, 0);
        let mut budget = CasReadBudget {
            objects: 160,
            bytes: 32 * 1024 * 1024,
        };
        assert_eq!(cas.read_budgeted(&sealed[1], &mut budget)?, Some(plan(1)));
        assert!(budget.objects <= 158);
        assert_eq!(plain, 0);
        assert!(stored * 20 < logical, "stored {stored} of {logical} bytes");
        let mut digests: Vec<Digest> = sealed.iter().map(|object| object.digest.clone()).collect();
        digests.sort();
        assert_eq!(cas.object_digests()?, digests);
        // Sealing the same bytes again finds the compact object.
        let stamp = cas.structural_stamp()?;
        assert_eq!(seal_plan(&cas, 33)?.digest, sealed[33].digest);
        assert_eq!(cas.structural_stamp()?, stamp);
        Ok(())
    }

    #[test]
    fn removing_or_expanding_a_base_keeps_the_objects_built_on_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let sealed: Vec<ObjectRef> = (0..12).map(|n| seal_plan(&cas, n)).collect::<Result<_>>()?;
        // A caller that needs a file gets one; the chain above it still reads.
        let path = cas.verified_object_path(&sealed[8])?;
        assert_eq!(fs::read(&path)?, plan(8));
        assert!(!compact_path(&path).exists());
        assert_eq!(cas.read_object(&sealed[11].digest)?, plan(11));
        for removed in [0, 8] {
            assert!(cas.remove_object(&sealed[removed].digest)?);
            assert!(!cas.object_exists(&sealed[removed].digest));
            assert!(!cas.remove_object(&sealed[removed].digest)?);
        }
        for n in (0..12).filter(|n| ![0, 8].contains(n)) {
            assert_eq!(cas.read_object(&sealed[n].digest)?, plan(n), "plan {n}");
        }
        // The chain hint may still name a removed base; sealing goes on.
        let next = seal_plan(&cas, 12)?;
        assert_eq!(cas.read_object(&next.digest)?, plan(12));
        Ok(())
    }

    #[test]
    fn a_damaged_base_is_reported_and_never_decoded_into_other_bytes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let first = seal_plan(&cas, 0)?;
        let second = seal_plan(&cas, 1)?;
        let base = compact_path(&cas.object_path(&first.digest)?);
        let mut bytes = fs::read(&base)?;
        let middle = bytes.len() / 2;
        bytes[middle] ^= 0xff;
        fs::write(&base, bytes)?;
        for object in [&first, &second] {
            assert!(cas.read_object(&object.digest).is_err());
            assert!(cas.verify_object(object).is_err());
        }
        assert!(seal_plan(&cas, 0).is_err(), "a damaged object is not silently replaced");
        assert_eq!(cas.read_object(&seal_plan(&cas, 2)?.digest)?, plan(2), "later objects start over");
        Ok(())
    }

    #[test]
    fn an_action_is_stored_as_if_its_two_objects_were_sealed_alone() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (together, alone) = (ContentStore::new(directory.path().join("a"))?, ContentStore::new(directory.path().join("b"))?);
        for n in [0, 1, 2, 1] {
            let transition = plan(n);
            let (first, second) = together.seal_action("transition", 7, &transition,
                |reference| Ok(serde_json::to_vec(&serde_json::json!({"transition": reference.digest, "text": String::from_utf8_lossy(&transition)}))?))?;
            let envelope = together.read_object(&second.digest)?;
            assert_eq!(together.read_object(&first.digest)?, transition);
            for (object, bytes, codec) in [(&first, &transition, "transition"), (&second, &envelope, "commit-admission")] {
                let single = alone.seal_object(bytes, "application/json", "commit-authority", codec, object.codec.major)?.object;
                assert_eq!((&single.digest, &single.codec), (&object.digest, &object.codec));
                assert_eq!(fs::read(compact_path(&together.object_path(&object.digest)?))?,
                    fs::read(compact_path(&alone.object_path(&object.digest)?))?);
            }
        }
        // The lock is free again, and a base still knows who needs it.
        let base = Digest::blake3(&plan(0));
        assert!(together.remove_object(&base)?);
        assert_eq!(together.read_object(&Digest::blake3(&plan(1)))?, plan(1));
        assert!(fs::read_dir(directory.path().join("a"))?.flatten()
            .all(|entry| !entry.file_name().to_string_lossy().starts_with(".object-")));
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn unusual_compact_files_are_refused_and_a_torn_dependency_line_loses_nothing() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let cas = ContentStore::new(directory.path().join("cas"))?;
        let object = seal_plan(&cas, 0)?;
        let path = cas.object_path(&object.digest)?;
        let compact = compact_path(&path);
        // A crash while a dependent was being recorded leaves half a line.
        fs::write(suffixed(&path, DEPENDENTS_SUFFIX), "blake3:0123")?;
        let dependent = seal_plan(&cas, 1)?;
        let original = fs::read(&compact)?;

        let mut long = original.clone();
        long.resize(original.len() + plan(0).len(), 0);
        fs::write(&compact, long)?;
        assert!(cas.read_object(&object.digest).is_err(), "a frame longer than its object");
        let outside = directory.path().join("outside");
        fs::write(&outside, &original)?;
        fs::remove_file(&compact)?;
        std::os::unix::fs::symlink(&outside, &compact)?;
        assert!(cas.read_object(&object.digest).is_err(), "a link out of the store");
        fs::remove_file(&compact)?;
        let name = std::ffi::CString::new(compact.as_os_str().as_encoded_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        assert!(cas.read_object(&object.digest).is_err(), "a pipe must not block the reader");
        fs::remove_file(&compact)?;

        fs::write(&compact, original)?;
        let list = suffixed(&path, DEPENDENTS_SUFFIX);
        let recorded = fs::read(&list)?;
        fs::remove_file(&list)?;
        std::os::unix::fs::symlink(&outside, &list)?;
        let before = fs::read(&outside)?;
        assert!(seal_plan(&cas, 2).is_err(), "a dependency list linking out of the store");
        assert_eq!(fs::read(&outside)?, before);
        fs::remove_file(&list)?;
        fs::write(&list, recorded)?;
        assert!(cas.remove_object(&object.digest)?);
        assert_eq!(cas.read_object(&dependent.digest)?, plan(1));
        Ok(())
    }

    /// Two stores share one root: one seals and expands, one removes.
    #[test]
    fn removal_racing_publication_never_strands_an_object() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let base = directory.path().join("cas");
        let (writer, collector) = (ContentStore::new(base.clone())?, ContentStore::new(base)?);
        let (send, receive) = std::sync::mpsc::channel::<ObjectRef>();
        let removed = std::thread::spawn(move || -> Result<Vec<Digest>> {
            let mut removed = Vec::new();
            for object in receive {
                collector.remove_object(&object.digest)?;
                removed.push(object.digest);
            }
            Ok(removed)
        });
        let mut kept = Vec::new();
        for n in 0..60 {
            let object = seal_plan(&writer, n)?;
            if n % 3 == 0 { kept.push((n, object)); continue; }
            send.send(object.clone())?;
            // Gone or whole, and never put back after its removal.
            if n % 3 == 1 { let _ = writer.verified_object_path(&object); }
            for (n, object) in kept.iter().rev().take(3) {
                assert_eq!(writer.read_object(&object.digest)?, plan(*n), "plan {n}");
            }
        }
        drop(send);
        for digest in removed.join().expect("collector")? {
            assert!(!writer.object_exists(&digest), "{digest} came back");
        }
        for (n, object) in kept { assert_eq!(writer.read_object(&object.digest)?, plan(n), "plan {n}"); }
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
    fn only_new_shards_make_an_object_wait_for_their_parents() -> Result<()> {
        let root = tempfile::tempdir()?;
        let base = root.path().join("cas");
        let store = ContentStore::new(base.clone())?;
        let sealed = store.seal_object(b"first", "text/plain", "test", "Test", 1)?;
        let path = store.object_path(&sealed.object.digest)?;
        let (shard, parent) = (path.parent().unwrap().to_path_buf(), path.parent().unwrap().parent().unwrap().to_path_buf());
        assert_eq!(store.unsettled_directories(&path), std::slice::from_ref(&shard), "this store synced the shard's own entry");
        let beside = parent.join("zz").join("object");
        fs::create_dir(beside.parent().unwrap())?;
        assert_eq!(store.unsettled_directories(&beside), [beside.parent().unwrap().to_path_buf(), parent.clone()],
            "a shard that somebody else just created is not taken as durable");
        std::thread::sleep(std::time::Duration::from_millis(60));
        // As a new process does.
        let reopened = ContentStore { settled: settle(&base), ..ContentStore::new(base)? };
        let link = SyncedLink::from_metadata(&fs::metadata(&path)?);
        #[cfg(target_os = "linux")]
        assert!(reopened.is_link_synced(&sealed.object.digest, link), "opening settled what was there");
        if fs::metadata(&shard)?.created().is_ok() {
            assert_eq!(reopened.unsettled_directories(&path), [shard]);
        }
        Ok(())
    }

    #[test]
    fn objects_are_synced_without_threads_and_a_failed_sync_is_returned() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let good = fs::File::create(directory.path().join("object"))?;
        // No address space holds this stack: every thread is refused.
        let refused = || std::thread::Builder::new().stack_size(1 << 60);
        assert!(refused().spawn(|| ()).is_err());
        sync_together(&[&good, &good, &good], refused)?;
        #[cfg(target_os = "linux")]
        {
            // procfs does not support fsync.
            let bad = fs::File::open("/proc/self/status")?;
            for worker in [std::thread::Builder::new as fn() -> _, refused] {
                assert!(sync_together(&[&good, &bad, &good], worker).is_err());
                assert!(sync_together(&[&good, &good, &bad], worker).is_err());
            }
        }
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

        // Make a required child directory unavailable before finish. A real
        // filesystem error at that barrier must prevent even starting the
        // ordinary root publication.
        let new_child = b"new child bytes";
        let mut withheld = None;
        let mut root_digest = None;
        let failed = cas.seal_graph_root("application/json", "test", "graph", 1, |graph| {
            let first = graph.write_object(original, "text/plain", "test", "raw", 1)?;
            let second = graph.write_object(new_child, "text/plain", "test", "raw", 1)?;
            let root = serde_json::to_vec(&serde_json::json!({"children":[first, second]}))?;
            root_digest = Some(Digest::blake3(&root));
            let path = cas.object_path(&Digest::blake3(new_child))?;
            assert!(!path.exists(), "an object is linked only after its bytes are synced");
            let shard = path.parent().unwrap().to_path_buf();
            fs::create_dir_all(shard.parent().unwrap())?;
            fs::write(&shard, b"no directory")?;
            withheld = Some(shard);
            Ok(root)
        });
        assert!(format!("{:#}", failed.unwrap_err()).contains("CAS graph publication"));
        let root_digest = root_digest.unwrap();
        assert!(!cas.object_exists(&root_digest));
        fs::remove_file(withheld.unwrap())?;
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
