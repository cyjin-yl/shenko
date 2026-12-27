//! Admit recovery without letting an unfamiliar database mutate its source.
//!
//! Common admission stays immutable. A genuine interrupted rollback migration
//! needs SQLite recovery first, so the exceptional path stages only the small
//! hot rollback journal and exposes the main database through a private
//! copy-on-write overlay VFS backed by the locked source file. Its source is
//! locked by SQLite's own VFS, not by unrelated flock locks. The staged VFS
//! cannot follow a super-journal back out into the original tree.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OpenFlags, ffi};
use std::{
    cell::UnsafeCell,
    collections::HashMap,
    ffi::{CStr, CString, c_char, c_int, c_void},
    fs::{File, OpenOptions},
    io::Write,
    marker::PhantomData,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{FileExt, MetadataExt, OpenOptionsExt},
        },
    },
    path::{Path, PathBuf},
    ptr::{self, NonNull},
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const LOCK_WAIT: Duration = Duration::from_secs(5);
const OVERLAY_BLOCK_SIZE: usize = 4096;

/// Another local opener or SQLite writer held the Node directory or file for
/// the whole admission wait. A later attempt can succeed.
#[derive(Debug)]
pub struct NodeBusy(pub(crate) &'static str);

impl std::fmt::Display for NodeBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NodeBusy {}

pub(super) struct InitializationLock {
    _directory: File,
}

pub(super) fn lock_initialization(dir: &Path) -> Result<InitializationLock> {
    let directory = OpenOptions::new().read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW).open(dir)?;
    let deadline = Instant::now() + LOCK_WAIT;
    loop {
        // The file remains alive until Node::open returns. No lock file is
        // created in an installation whose ownership is not established yet.
        if unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            return Ok(InitializationLock { _directory: directory });
        }
        let error = std::io::Error::last_os_error();
        if !matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted) {
            return Err(error.into());
        }
        if Instant::now() >= deadline { return Err(NodeBusy("node initialization is busy").into()); }
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn validate_existing(db: &Path) -> Result<()> {
    let main = std::fs::symlink_metadata(db)?;
    ensure!(main.is_file() && main.nlink() == 1 && !main.file_type().is_symlink(),
        "node main must be one private regular file with one link");
    let journal = sidecar(db, "-journal");
    // Any sidecar requires the confined staged preflight even when the main
    // image happens to validate. Inspect the journal after excluding writers:
    // an unlocked sample can race with a commit deleting its journal.
    if sidecar_present(&journal)? || sidecar_present(&sidecar(db, "-wal"))?
        || sidecar_present(&sidecar(db, "-shm"))?
    {
        return recover_private(db)
            .with_context(|| "node sidecar admission failed");
    }
    let Err(original_error) = validate_immutable(db) else { return Ok(()) };
    // A pre-existing writer can commit between failed immutable admission and
    // this fallback, including deleting its DELETE journal. Sample presence
    // only after acquiring the same SQLite file exclusion that stops writers.
    recover_private(db)
        .with_context(|| format!("immutable node admission failed ({original_error}); private recovery rejected"))
}

/// Validate the main file as written, without SQLite locks or journal replay.
fn validate_immutable(db: &Path) -> Result<()> {
    let mut connection = Connection::open_with_flags(
        super::readonly_uri(db)?,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    let tx = connection.transaction()?;
    super::validate_installation(&tx)?;
    tx.commit()?;
    Ok(())
}

fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_os_string();
    name.push(suffix);
    name.into()
}

fn c_path(path: &Path) -> Result<CString> {
    Ok(CString::new(path.as_os_str().as_bytes())?)
}

fn sqlite_ok(code: c_int, operation: &str) -> Result<()> {
    ensure!(code == ffi::SQLITE_OK, "SQLite VFS {operation} failed ({code})");
    Ok(())
}

/// A native SQLite file, with no pager and therefore no recovery. MAIN_DB
/// tracking is intentional even for journals: closing a raw Rust descriptor
/// could cancel locks on an unrelated database hardlinked to that file.
struct SqliteSource {
    file: NonNull<ffi::sqlite3_file>,
    filename: ffi::sqlite3_filename,
    vfs: *mut ffi::sqlite3_vfs,
    path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    size: u64,
    nlink: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileIdentity {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            nlink: meta.nlink(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

impl SqliteSource {
    fn open(db: &Path, writable: bool) -> Result<Self> {
        let db = std::path::absolute(db)?;
        unsafe {
            sqlite_ok(ffi::sqlite3_initialize(), "initialize")?;
            let vfs = ffi::sqlite3_vfs_find(ptr::null());
            ensure!(!vfs.is_null() && (*vfs).szOsFile > 0, "SQLite default VFS unavailable");
            ensure!(!(*vfs).zName.is_null() && CStr::from_ptr((*vfs).zName).to_bytes() == b"unix",
                "rollback admission requires the bundled Unix locking VFS");
            let bytes = usize::try_from((*vfs).szOsFile)?;
            let allocation = ffi::sqlite3_malloc64(bytes as u64).cast::<ffi::sqlite3_file>();
            let file = NonNull::new(allocation).context("SQLite VFS file allocation failed")?;
            ptr::write_bytes(allocation.cast::<u8>(), 0, bytes);
            let mut owned = Self { file, filename: ptr::null(), vfs, path: db };
            let main = c_path(&owned.path)?;
            let journal = c_path(&sidecar(&owned.path, "-journal"))?;
            let wal = c_path(&sidecar(&owned.path, "-wal"))?;
            // VFS filenames carry SQLite metadata beyond the first NUL. A lone
            // CString is not the public xOpen filename contract.
            owned.filename = ffi::sqlite3_create_filename(main.as_ptr(), journal.as_ptr(), wal.as_ptr(), 0, ptr::null_mut());
            ensure!(!owned.filename.is_null(), "SQLite VFS filename allocation failed");
            let open = (*vfs).xOpen.context("SQLite VFS xOpen unavailable")?;
            let mut actual_flags = 0;
            let mode = if writable { ffi::SQLITE_OPEN_READWRITE } else { ffi::SQLITE_OPEN_READONLY };
            sqlite_ok(open(vfs, owned.filename, allocation,
                mode | ffi::SQLITE_OPEN_MAIN_DB | ffi::SQLITE_OPEN_NOFOLLOW,
                &mut actual_flags), "open existing source")?;
            ensure!(actual_flags & mode != 0, "SQLite source did not grant its required open mode");
            owned.check_path()?;
            Ok(owned)
        }
    }

    fn lock_exclusive(&self) -> Result<()> {
        let lock = self.methods()?.xLock.context("SQLite VFS xLock unavailable")?;
        let unlock = self.methods()?.xUnlock.context("SQLite VFS xUnlock unavailable")?;
        let deadline = Instant::now() + LOCK_WAIT;
        loop {
            let shared = unsafe { lock(self.file.as_ptr(), ffi::SQLITE_LOCK_SHARED) };
            let code = if shared == ffi::SQLITE_OK {
                unsafe { lock(self.file.as_ptr(), ffi::SQLITE_LOCK_EXCLUSIVE) }
            } else { shared };
            if code == ffi::SQLITE_OK { return self.check_path(); }
            // A RESERVED writer needs us to release SHARED before it can
            // commit. Never wait for that writer while blocking its progress.
            let released = unsafe { unlock(self.file.as_ptr(), ffi::SQLITE_LOCK_NONE) };
            if code != ffi::SQLITE_BUSY { sqlite_ok(code, "lock source")?; }
            sqlite_ok(released, "release contended source lock")?;
            if Instant::now() >= deadline { return Err(NodeBusy("node recovery source is busy").into()); }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn methods(&self) -> Result<&ffi::sqlite3_io_methods> {
        unsafe { (*self.file.as_ptr()).pMethods.as_ref().context("SQLite VFS file methods unavailable") }
    }

    fn check_path(&self) -> Result<()> {
        let control = self.methods()?.xFileControl.context("SQLite VFS xFileControl unavailable")?;
        let mut moved: c_int = 0;
        sqlite_ok(unsafe { control(self.file.as_ptr(), ffi::SQLITE_FCNTL_HAS_MOVED,
            (&mut moved as *mut c_int).cast()) }, "check source identity")?;
        ensure!(moved == 0, "node recovery source path changed");
        Ok(())
    }

    /// Verify path identity and physical/VFS size without opening a second fd
    /// to the locked inode (closing any fd to the same inode drops POSIX locks).
    fn verified_identity(&self) -> Result<(u64, FileIdentity)> {
        self.check_path()?;
        let size = self.methods()?.xFileSize.context("SQLite VFS xFileSize unavailable")?;
        let mut length: i64 = 0;
        sqlite_ok(unsafe { size(self.file.as_ptr(), &mut length) }, "size source")?;
        let physical = std::fs::symlink_metadata(&self.path)?;
        // unixFileSize maps a physical one-byte file to zero. That must not
        // turn an incomplete foreign file into an exact empty-file view.
        ensure!(
            physical.is_file()
                && !physical.file_type().is_symlink()
                && physical.nlink() == 1
                && length >= 0
                && physical.len() == length as u64,
            "SQLite source size does not describe its physical bytes"
        );
        Ok((length as u64, FileIdentity::from_metadata(&physical)))
    }

    /// Read directly through the locked SQLite file handle without opening an
    /// extra OS descriptor on the same inode.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        let read = self.methods()?.xRead.context("SQLite VFS xRead unavailable")?;
        let amount = c_int::try_from(buf.len())?;
        let offset = i64::try_from(offset)?;
        sqlite_ok(
            unsafe { read(self.file.as_ptr(), buf.as_mut_ptr().cast(), amount, offset) },
            "read source",
        )
    }

    fn copy_to(&self, output: &mut impl Write) -> Result<(blake3::Hash, u64)> {
        self.check_path()?;
        let methods = self.methods()?;
        let size = methods.xFileSize.context("SQLite VFS xFileSize unavailable")?;
        let read = methods.xRead.context("SQLite VFS xRead unavailable")?;
        let mut length: i64 = 0;
        sqlite_ok(unsafe { size(self.file.as_ptr(), &mut length) }, "size source")?;
        let physical = std::fs::symlink_metadata(&self.path)?;
        // unixFileSize maps a physical one-byte file to zero. That must not
        // turn an incomplete foreign file into an exact empty-file receipt.
        ensure!(physical.is_file() && length >= 0 && physical.len() == length as u64,
            "SQLite source size does not describe its physical bytes");
        let mut offset: i64 = 0;
        let mut buffer = [0u8; 65536];
        let mut digest = blake3::Hasher::new();
        while offset < length {
            let amount = usize::try_from((length - offset).min(buffer.len() as i64))?;
            sqlite_ok(unsafe { read(self.file.as_ptr(), buffer.as_mut_ptr().cast(), amount as c_int, offset) }, "read source")?;
            digest.update(&buffer[..amount]);
            output.write_all(&buffer[..amount])?;
            offset += amount as i64;
        }
        let mut after: i64 = 0;
        sqlite_ok(unsafe { size(self.file.as_ptr(), &mut after) }, "recheck source size")?;
        ensure!(after == length && std::fs::symlink_metadata(&self.path)?.len() == length as u64,
            "node recovery source changed while captured");
        self.check_path()?;
        Ok((digest.finalize(), length as u64))
    }

    fn first_byte(&self) -> Result<u8> {
        let read = self.methods()?.xRead.context("SQLite VFS xRead unavailable")?;
        let mut byte = 0u8;
        sqlite_ok(unsafe { read(self.file.as_ptr(), (&mut byte as *mut u8).cast(), 1, 0) }, "read source")?;
        Ok(byte)
    }
}

impl Drop for SqliteSource {
    fn drop(&mut self) {
        unsafe {
            if let Some(methods) = (*self.file.as_ptr()).pMethods.as_ref() {
                if let Some(unlock) = methods.xUnlock { let _ = unlock(self.file.as_ptr(), ffi::SQLITE_LOCK_NONE); }
                if let Some(close) = methods.xClose { let _ = close(self.file.as_ptr()); }
            }
            if !self.filename.is_null() { ffi::sqlite3_free_filename(self.filename); }
            ffi::sqlite3_free(self.file.as_ptr().cast());
        }
    }
}

fn journal_source(journal: &Path, db: &Path) -> Result<SqliteSource> {
    let main = std::fs::symlink_metadata(db)?;
    let meta = std::fs::symlink_metadata(journal)?;
    ensure!(meta.is_file() && meta.nlink() == 1 && !meta.file_type().is_symlink()
        && (meta.dev(), meta.ino()) != (main.dev(), main.ino()),
        "recovery journal must be a separate single-link regular file");
    SqliteSource::open(journal, false)
}

fn journal_to(journal: &Path, db: &Path, output: &mut impl Write) -> Result<(blake3::Hash, u64)> {
    journal_source(journal, db)?.copy_to(output)
}

/// SQLite replays a rollback journal only when it is hot: present, non-empty
/// and starting with a non-zero byte while no connection holds RESERVED. A
/// writer stopped before its first journal sync leaves a zeroed header, which
/// the pager ignores; a live writer's journal is gone once EXCLUSIVE is held.
fn journal_hot(journal: &Path, db: &Path) -> Result<bool> {
    if !sidecar_present(journal)? { return Ok(false); }
    let source = journal_source(journal, db)?;
    Ok(std::fs::symlink_metadata(journal)?.len() > 0 && source.first_byte()? != 0)
}

fn private_file(path: &Path) -> Result<File> {
    Ok(OpenOptions::new().write(true).create_new(true).mode(0o600).open(path)?)
}

fn sidecar_present(path: &Path) -> Result<bool> {
    Ok(sidecar_meta(path)?.is_some())
}

fn sidecar_meta(path: &Path) -> Result<Option<std::fs::Metadata>> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn recover_private(db: &Path) -> Result<()> {
    let _ = recover_private_in(db, None)?;
    Ok(())
}

fn recover_private_in(db: &Path, stage_parent: Option<&Path>) -> Result<(u64, u64)> {
    let source = SqliteSource::open(db, true)?;
    source.lock_exclusive()?;
    let journal = sidecar(db, "-journal");
    // Node writes DELETE journals. Do not silently discard WAL state while
    // deciding whether an otherwise unrecognized source belongs to Node.
    ensure!(sidecar_meta(&sidecar(db, "-wal"))?.is_none() && sidecar_meta(&sidecar(db, "-shm"))?.is_none(),
        "rollback admission does not ignore WAL sidecars");
    // Writers are excluded here. Without a hot journal SQLite reads the main
    // file exactly as it stands, so it is validated in place: staging a
    // recovery view on every overlap with an ordinary write is unnecessary.
    // Only a genuinely interrupted writer reaches the stage.
    if !journal_hot(&journal, db)? {
        validate_immutable(db)?;
        return Ok((0, 0));
    }
    let (base_size, before_identity) = source.verified_identity()?;
    let mut stage_builder = tempfile::Builder::new();
    stage_builder.prefix("shenko-node-recovery-");
    let stage = match stage_parent {
        Some(parent) => stage_builder.tempdir_in(parent)?,
        None => stage_builder.tempdir()?,
    };
    let stage_dir = stage.path().canonicalize()?;
    let virtual_db = stage_dir.join("node.sqlite3");
    // Copy only the small hot rollback journal into the private stage. The
    // main database is never copied into TMPDIR; reads pass through the locked
    // SQLite source and rollback writes stay inside the private CoW overlay.
    let (journal_digest, journal_bytes) = if sidecar_present(&journal)? {
        let (digest, bytes) =
            journal_to(&journal, db, &mut private_file(&sidecar(&virtual_db, "-journal"))?)?;
        (Some(digest), bytes)
    } else {
        (None, 0)
    };
    let restricted = RecoveryVfs::register(&source, base_size, &virtual_db, &stage_dir)?;
    let validation = (|| -> Result<()> {
        let mut connection = Connection::open_with_flags_and_vfs(
            &virtual_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            restricted.name.to_str()?,
        )?;
        let tx = connection.transaction()?;
        super::validate_installation(&tx)?;
        tx.commit()?;
        connection.close().map_err(|(_, error)| error)?;
        Ok(())
    })();
    let denied = restricted.denied.load(Ordering::Relaxed);
    let overlay_bytes = restricted.overlay_bytes();
    drop(restricted);
    ensure!(!denied, "private recovery requested outside-stage, WAL or extension IO");
    validation?;
    let (after_size, after_identity) = source.verified_identity()?;
    let current_journal = if sidecar_present(&journal)? {
        Some(journal_to(&journal, db, &mut std::io::sink())?.0)
    } else {
        None
    };
    ensure!(
        after_size == base_size
            && after_identity == before_identity
            && current_journal == journal_digest
            && sidecar_meta(&sidecar(db, "-wal"))?.is_none()
            && sidecar_meta(&sidecar(db, "-shm"))?.is_none(),
        "node recovery source changed after private validation"
    );
    // Drop the independent VFS lock before the ordinary pager opens the source.
    // The directory guard still serializes cooperating openers. This is not an
    // atomic transfer against hostile replacement inside the private root.
    Ok((journal_bytes, overlay_bytes))
}

/// Private copy-on-write block overlay over a locked read-only `SqliteSource`.
///
/// Clean blocks are read straight from `source` via SQLite's own `xRead`
/// without opening another OS file descriptor on the locked inode. Dirty
/// blocks are spilled to a private file inside the temporary stage directory
/// so both disk and memory usage stay proportional to the dirty pages written
/// by rollback recovery rather than the full main database size.
struct OverlayStore {
    source: *const SqliteSource,
    valid_base_limit: u64,
    logical_size: u64,
    blocks: HashMap<u64, u64>,
    free_slots: Vec<u64>,
    next_slot: u64,
    spill_path: PathBuf,
    spill_file: Option<File>,
}

// Safety: `OverlayStore` is only accessed while protected by `RecoveryVfs`'s
// `Mutex`, and `RecoveryVfs<'a>` statically ties its lifetime to `&'a SqliteSource`.
unsafe impl Send for OverlayStore {}

impl OverlayStore {
    fn new(source: *const SqliteSource, base_size: u64, stage_dir: &Path) -> Self {
        Self {
            source,
            valid_base_limit: base_size,
            logical_size: base_size,
            blocks: HashMap::new(),
            free_slots: Vec::new(),
            next_slot: 0,
            spill_path: stage_dir.join("overlay.blocks"),
            spill_file: None,
        }
    }

    fn ensure_spill_file(&mut self) -> std::io::Result<&File> {
        if let Some(ref file) = self.spill_file {
            return Ok(file);
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&self.spill_path)?;
        Ok(self.spill_file.insert(file))
    }

    fn spill_bytes(&self) -> u64 {
        self.spill_file
            .as_ref()
            .and_then(|file| file.metadata().ok())
            .map_or(0, |meta| meta.len())
    }

    fn read_source(&self, offset: u64, buf: &mut [u8]) -> Result<(), c_int> {
        // Safety: `RecoveryVfs<'a>` borrows `source` for its entire lifetime.
        let source = unsafe { &*self.source };
        source.read_at(offset, buf).map_err(|_| ffi::SQLITE_IOERR_READ)
    }

    fn write_io_error(err: &std::io::Error) -> c_int {
        if err.raw_os_error() == Some(libc::ENOSPC) {
            ffi::SQLITE_FULL
        } else {
            ffi::SQLITE_IOERR_WRITE
        }
    }

    fn read(&self, offset: u64, buf: &mut [u8]) -> c_int {
        if buf.is_empty() {
            return ffi::SQLITE_OK;
        }
        let available = self.logical_size.saturating_sub(offset).min(buf.len() as u64) as usize;
        let short = available < buf.len();
        if short {
            buf[available..].fill(0);
        }
        let mut pos = offset;
        let mut filled = 0usize;
        while filled < available {
            let block_idx = pos / OVERLAY_BLOCK_SIZE as u64;
            let in_block = (pos % OVERLAY_BLOCK_SIZE as u64) as usize;
            let chunk = (available - filled).min(OVERLAY_BLOCK_SIZE - in_block);
            let dst = &mut buf[filled..filled + chunk];
            if let Some(&slot) = self.blocks.get(&block_idx) {
                let Some(file) = self.spill_file.as_ref() else {
                    return ffi::SQLITE_IOERR_READ;
                };
                let Some(spill_offset) = slot
                    .checked_mul(OVERLAY_BLOCK_SIZE as u64)
                    .and_then(|base| base.checked_add(in_block as u64))
                else {
                    return ffi::SQLITE_IOERR_READ;
                };
                if file.read_exact_at(dst, spill_offset).is_err() {
                    return ffi::SQLITE_IOERR_READ;
                }
            } else {
                let base_avail = self
                    .valid_base_limit
                    .saturating_sub(pos)
                    .min(chunk as u64) as usize;
                if base_avail > 0
                    && let Err(code) = self.read_source(pos, &mut dst[..base_avail])
                {
                    return code;
                }
                if base_avail < chunk {
                    dst[base_avail..].fill(0);
                }
            }
            pos += chunk as u64;
            filled += chunk;
        }
        if short { ffi::SQLITE_IOERR_SHORT_READ } else { ffi::SQLITE_OK }
    }

    fn write(&mut self, offset: u64, data: &[u8]) -> c_int {
        if data.is_empty() {
            return ffi::SQLITE_OK;
        }
        let Some(end) = offset.checked_add(data.len() as u64) else {
            return ffi::SQLITE_IOERR_WRITE;
        };
        if i64::try_from(end).is_err() {
            return ffi::SQLITE_IOERR_WRITE;
        }
        let mut pos = offset;
        let mut consumed = 0usize;
        while consumed < data.len() {
            let block_idx = pos / OVERLAY_BLOCK_SIZE as u64;
            let in_block = (pos % OVERLAY_BLOCK_SIZE as u64) as usize;
            let chunk = (data.len() - consumed).min(OVERLAY_BLOCK_SIZE - in_block);
            let src = &data[consumed..consumed + chunk];
            if let Some(&slot) = self.blocks.get(&block_idx) {
                let Some(spill_offset) = slot
                    .checked_mul(OVERLAY_BLOCK_SIZE as u64)
                    .and_then(|base| base.checked_add(in_block as u64))
                else {
                    return ffi::SQLITE_IOERR_WRITE;
                };
                let file = match self.ensure_spill_file() {
                    Ok(file) => file,
                    Err(err) => return Self::write_io_error(&err),
                };
                if let Err(err) = file.write_all_at(src, spill_offset) {
                    return Self::write_io_error(&err);
                }
            } else {
                let mut block_buf = [0u8; OVERLAY_BLOCK_SIZE];
                if chunk < OVERLAY_BLOCK_SIZE {
                    let block_start = block_idx * OVERLAY_BLOCK_SIZE as u64;
                    let base_avail = self
                        .valid_base_limit
                        .saturating_sub(block_start)
                        .min(OVERLAY_BLOCK_SIZE as u64) as usize;
                    if base_avail > 0
                        && self.read_source(block_start, &mut block_buf[..base_avail]).is_err()
                    {
                        return ffi::SQLITE_IOERR_READ;
                    }
                }
                block_buf[in_block..in_block + chunk].copy_from_slice(src);
                let slot = match self.free_slots.pop() {
                    Some(slot) => slot,
                    None => {
                        let slot = self.next_slot;
                        let Some(next) = slot.checked_add(1) else {
                            return ffi::SQLITE_IOERR_WRITE;
                        };
                        self.next_slot = next;
                        slot
                    }
                };
                let Some(spill_offset) = slot.checked_mul(OVERLAY_BLOCK_SIZE as u64) else {
                    self.free_slots.push(slot);
                    return ffi::SQLITE_IOERR_WRITE;
                };
                let file = match self.ensure_spill_file() {
                    Ok(file) => file,
                    Err(err) => {
                        self.free_slots.push(slot);
                        return Self::write_io_error(&err);
                    }
                };
                if let Err(err) = file.write_all_at(&block_buf, spill_offset) {
                    self.free_slots.push(slot);
                    return Self::write_io_error(&err);
                }
                self.blocks.insert(block_idx, slot);
            }
            pos += chunk as u64;
            consumed += chunk;
        }
        self.logical_size = self.logical_size.max(end);
        ffi::SQLITE_OK
    }

    fn truncate(&mut self, new_size: u64) -> c_int {
        if i64::try_from(new_size).is_err() {
            return ffi::SQLITE_IOERR_TRUNCATE;
        }
        if new_size < self.logical_size {
            self.logical_size = new_size;
            self.valid_base_limit = self.valid_base_limit.min(new_size);
            let keep_blocks = new_size.div_ceil(OVERLAY_BLOCK_SIZE as u64);
            let removed: Vec<u64> = self
                .blocks
                .keys()
                .copied()
                .filter(|&idx| idx >= keep_blocks)
                .collect();
            for idx in removed {
                if let Some(slot) = self.blocks.remove(&idx) {
                    self.free_slots.push(slot);
                }
            }
            let tail_start = (new_size % OVERLAY_BLOCK_SIZE as u64) as usize;
            if tail_start != 0 {
                let boundary_idx = new_size / OVERLAY_BLOCK_SIZE as u64;
                if let Some(&slot) = self.blocks.get(&boundary_idx) {
                    let Some(spill_offset) = slot
                        .checked_mul(OVERLAY_BLOCK_SIZE as u64)
                        .and_then(|base| base.checked_add(tail_start as u64))
                    else {
                        return ffi::SQLITE_IOERR_TRUNCATE;
                    };
                    let zeros = [0u8; OVERLAY_BLOCK_SIZE];
                    let Some(file) = self.spill_file.as_ref() else {
                        return ffi::SQLITE_IOERR_TRUNCATE;
                    };
                    if file
                        .write_all_at(&zeros[..OVERLAY_BLOCK_SIZE - tail_start], spill_offset)
                        .is_err()
                    {
                        return ffi::SQLITE_IOERR_TRUNCATE;
                    }
                }
            }
        } else if new_size > self.logical_size {
            self.logical_size = new_size;
        }
        ffi::SQLITE_OK
    }
}

#[repr(C)]
struct OverlaySqliteFile {
    base: ffi::sqlite3_file,
    handle: *mut OverlayHandle,
}

struct OverlayHandle {
    overlay: *const Mutex<OverlayStore>,
    lock_level: c_int,
    read_only: bool,
}

static OVERLAY_IO_METHODS: ffi::sqlite3_io_methods = ffi::sqlite3_io_methods {
    iVersion: 1,
    xClose: Some(overlay_close),
    xRead: Some(overlay_read),
    xWrite: Some(overlay_write),
    xTruncate: Some(overlay_truncate),
    xSync: Some(overlay_sync),
    xFileSize: Some(overlay_file_size),
    xLock: Some(overlay_lock),
    xUnlock: Some(overlay_unlock),
    xCheckReservedLock: Some(overlay_check_reserved_lock),
    xFileControl: Some(overlay_file_control),
    xSectorSize: Some(overlay_sector_size),
    xDeviceCharacteristics: Some(overlay_device_characteristics),
    xShmMap: None,
    xShmLock: None,
    xShmBarrier: None,
    xShmUnmap: None,
    xFetch: None,
    xUnfetch: None,
};

unsafe fn overlay_handle<'a>(file: *mut ffi::sqlite3_file) -> Option<&'a mut OverlayHandle> {
    if file.is_null() {
        return None;
    }
    let handle = unsafe { (*file.cast::<OverlaySqliteFile>()).handle };
    if handle.is_null() {
        return None;
    }
    Some(unsafe { &mut *handle })
}

unsafe extern "C" fn overlay_close(file: *mut ffi::sqlite3_file) -> c_int {
    if file.is_null() {
        return ffi::SQLITE_OK;
    }
    unsafe {
        let overlay_file = file.cast::<OverlaySqliteFile>();
        if !(*overlay_file).handle.is_null() {
            drop(Box::from_raw((*overlay_file).handle));
            (*overlay_file).handle = ptr::null_mut();
        }
        (*overlay_file).base.pMethods = ptr::null();
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn overlay_read(
    file: *mut ffi::sqlite3_file,
    buf: *mut c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_READ;
    };
    if amount < 0 || offset < 0 {
        return ffi::SQLITE_IOERR_READ;
    }
    if amount == 0 {
        return ffi::SQLITE_OK;
    }
    if buf.is_null() {
        return ffi::SQLITE_IOERR_READ;
    }
    let slice = unsafe { std::slice::from_raw_parts_mut(buf.cast::<u8>(), amount as usize) };
    let Ok(store) = (unsafe { &*handle.overlay }).lock() else {
        return ffi::SQLITE_IOERR_READ;
    };
    store.read(offset as u64, slice)
}

unsafe extern "C" fn overlay_write(
    file: *mut ffi::sqlite3_file,
    buf: *const c_void,
    amount: c_int,
    offset: ffi::sqlite3_int64,
) -> c_int {
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    if handle.read_only {
        return ffi::SQLITE_READONLY;
    }
    if amount < 0 || offset < 0 {
        return ffi::SQLITE_IOERR_WRITE;
    }
    if amount == 0 {
        return ffi::SQLITE_OK;
    }
    if buf.is_null() {
        return ffi::SQLITE_IOERR_WRITE;
    }
    let slice = unsafe { std::slice::from_raw_parts(buf.cast::<u8>(), amount as usize) };
    let Ok(mut store) = (unsafe { &*handle.overlay }).lock() else {
        return ffi::SQLITE_IOERR_WRITE;
    };
    store.write(offset as u64, slice)
}

unsafe extern "C" fn overlay_truncate(
    file: *mut ffi::sqlite3_file,
    size: ffi::sqlite3_int64,
) -> c_int {
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_TRUNCATE;
    };
    if handle.read_only {
        return ffi::SQLITE_READONLY;
    }
    if size < 0 {
        return ffi::SQLITE_IOERR_TRUNCATE;
    }
    let Ok(mut store) = (unsafe { &*handle.overlay }).lock() else {
        return ffi::SQLITE_IOERR_TRUNCATE;
    };
    store.truncate(size as u64)
}

unsafe extern "C" fn overlay_sync(_file: *mut ffi::sqlite3_file, _flags: c_int) -> c_int {
    ffi::SQLITE_OK
}

unsafe extern "C" fn overlay_file_size(
    file: *mut ffi::sqlite3_file,
    size_out: *mut ffi::sqlite3_int64,
) -> c_int {
    if size_out.is_null() {
        return ffi::SQLITE_IOERR_FSTAT;
    }
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_FSTAT;
    };
    let Ok(store) = (unsafe { &*handle.overlay }).lock() else {
        return ffi::SQLITE_IOERR_FSTAT;
    };
    let Ok(length) = i64::try_from(store.logical_size) else {
        return ffi::SQLITE_IOERR_FSTAT;
    };
    unsafe { *size_out = length; }
    ffi::SQLITE_OK
}

unsafe extern "C" fn overlay_lock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_LOCK;
    };
    handle.lock_level = handle.lock_level.max(level);
    ffi::SQLITE_OK
}

unsafe extern "C" fn overlay_unlock(file: *mut ffi::sqlite3_file, level: c_int) -> c_int {
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_UNLOCK;
    };
    handle.lock_level = handle.lock_level.min(level);
    ffi::SQLITE_OK
}

unsafe extern "C" fn overlay_check_reserved_lock(
    file: *mut ffi::sqlite3_file,
    result: *mut c_int,
) -> c_int {
    if result.is_null() {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    }
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR_CHECKRESERVEDLOCK;
    };
    unsafe {
        *result = i32::from(handle.lock_level >= ffi::SQLITE_LOCK_RESERVED);
    }
    ffi::SQLITE_OK
}

unsafe extern "C" fn overlay_file_control(
    file: *mut ffi::sqlite3_file,
    op: c_int,
    arg: *mut c_void,
) -> c_int {
    let Some(handle) = (unsafe { overlay_handle(file) }) else {
        return ffi::SQLITE_IOERR;
    };
    match op {
        ffi::SQLITE_FCNTL_LOCKSTATE => {
            if arg.is_null() {
                return ffi::SQLITE_IOERR;
            }
            unsafe { *arg.cast::<c_int>() = handle.lock_level; }
            ffi::SQLITE_OK
        }
        ffi::SQLITE_FCNTL_HAS_MOVED => {
            if arg.is_null() {
                return ffi::SQLITE_IOERR;
            }
            unsafe { *arg.cast::<c_int>() = 0; }
            ffi::SQLITE_OK
        }
        _ => ffi::SQLITE_NOTFOUND,
    }
}

unsafe extern "C" fn overlay_sector_size(_file: *mut ffi::sqlite3_file) -> c_int {
    OVERLAY_BLOCK_SIZE as c_int
}

unsafe extern "C" fn overlay_device_characteristics(_file: *mut ffi::sqlite3_file) -> c_int {
    0
}

/// Only pager file requests for these exact staged names may reach the OS.
/// A denied master/super-journal lookup is sticky: SQLite must not interpret an
/// outside path as merely absent and thereby produce an admitted false view.
#[repr(C)]
struct RecoveryVfs<'a> {
    // Must stay the first field so `*mut sqlite3_vfs` casts back to `RecoveryVfs`.
    // The SQLite registry can update pNext while another VFS is registered.
    raw: UnsafeCell<ffi::sqlite3_vfs>,
    base: *mut ffi::sqlite3_vfs,
    allowed: [CString; 4],
    overlay: Mutex<OverlayStore>,
    denied: AtomicBool,
    name: CString,
    _source: PhantomData<&'a SqliteSource>,
}

impl<'a> RecoveryVfs<'a> {
    fn register(
        source: &'a SqliteSource,
        base_size: u64,
        virtual_db: &Path,
        stage_dir: &Path,
    ) -> Result<Box<Self>> {
        // SQLite's built-in Unix VFS stats the main database path when opening
        // its `-journal` sidecar (via `findCreateFileMode`) to inherit file
        // permissions. Keep a 0-byte 0600 anchor file in the private stage;
        // all main-DB IO still goes exclusively through `OverlaySqliteFile`.
        drop(private_file(virtual_db)?);
        let base = source.vfs;
        let name = CString::new(format!("shenko-recovery-{}", shenko_types::ids::EntityId::new()))?;
        let overlay_os_file = c_int::try_from(std::mem::size_of::<OverlaySqliteFile>())?;
        // SQLite's registry mutates pNext under its own mutex. Read only the
        // built-in Unix descriptor's immutable fields, never its whole header.
        let raw = unsafe { ffi::sqlite3_vfs {
            iVersion: (*base).iVersion,
            szOsFile: (*base).szOsFile.max(overlay_os_file),
            mxPathname: (*base).mxPathname,
            pNext: ptr::null_mut(),
            zName: name.as_ptr(),
            pAppData: (*base).pAppData,
            xOpen: Some(stage_open),
            xDelete: Some(stage_delete),
            xAccess: Some(stage_access),
            xFullPathname: Some(stage_full_path),
            xDlOpen: Some(stage_no_extension),
            xDlError: (*base).xDlError,
            xDlSym: (*base).xDlSym,
            xDlClose: (*base).xDlClose,
            xRandomness: (*base).xRandomness,
            xSleep: (*base).xSleep,
            xCurrentTime: (*base).xCurrentTime,
            xGetLastError: (*base).xGetLastError,
            xCurrentTimeInt64: (*base).xCurrentTimeInt64,
            xSetSystemCall: (*base).xSetSystemCall,
            xGetSystemCall: (*base).xGetSystemCall,
            xNextSystemCall: (*base).xNextSystemCall,
        } };
        let owned = Box::new(Self {
            // Keep default pAppData for unchanged callbacks; changed callbacks
            // explicitly delegate using the original descriptor pointer.
            raw: UnsafeCell::new(raw),
            base,
            allowed: [
                c_path(virtual_db)?,
                c_path(&sidecar(virtual_db, "-journal"))?,
                c_path(&sidecar(virtual_db, "-wal"))?,
                c_path(&sidecar(virtual_db, "-shm"))?,
            ],
            overlay: Mutex::new(OverlayStore::new(source as *const SqliteSource, base_size, stage_dir)),
            denied: AtomicBool::new(false),
            name,
            _source: PhantomData,
        });
        sqlite_ok(unsafe { ffi::sqlite3_vfs_register(owned.raw.get(), 0) }, "register private stage")?;
        Ok(owned)
    }

    fn overlay_bytes(&self) -> u64 {
        self.overlay
            .lock()
            .map(|store| store.spill_bytes())
            .unwrap_or(0)
    }

    unsafe fn matches(&self, path: *const c_char, index: usize) -> bool {
        !path.is_null() && self.allowed[index].as_bytes() == unsafe { CStr::from_ptr(path) }.to_bytes()
    }

    unsafe fn permits(&self, path: *const c_char) -> bool {
        let permitted = !path.is_null() && self.allowed.iter()
            .any(|allowed| allowed.as_bytes() == unsafe { CStr::from_ptr(path) }.to_bytes());
        if !permitted { self.denied.store(true, Ordering::Relaxed); }
        permitted
    }
}

impl Drop for RecoveryVfs<'_> {
    fn drop(&mut self) {
        // Every staged Connection is scoped inside recover_private and closes
        // before this registration and its callback state are dropped.
        unsafe { ffi::sqlite3_vfs_unregister(self.raw.get()); }
    }
}

unsafe extern "C" fn stage_open(vfs: *mut ffi::sqlite3_vfs, name: ffi::sqlite3_filename,
    file: *mut ffi::sqlite3_file, flags: c_int, actual: *mut c_int) -> c_int {
    unsafe {
        let state = &*vfs.cast::<RecoveryVfs<'_>>();
        // Unix xShmMap/xShmUnmap bypass VFS namespace callbacks. This is a
        // DELETE-journal recovery path: stop before opening any WAL, which
        // precedes shared-memory IO in the bundled pager.
        let wal = flags & ffi::SQLITE_OPEN_WAL != 0;
        let is_main = state.matches(name, 0) && (flags & ffi::SQLITE_OPEN_MAIN_DB != 0);
        let is_journal = state.matches(name, 1) && (flags & ffi::SQLITE_OPEN_MAIN_JOURNAL != 0);
        if wal || (!is_main && !is_journal) {
            state.denied.store(true, Ordering::Relaxed);
            if !file.is_null() { (*file).pMethods = ptr::null(); }
            return ffi::SQLITE_CANTOPEN;
        }
        if is_main {
            if file.is_null() {
                return ffi::SQLITE_CANTOPEN;
            }
            let overlay_file = file.cast::<OverlaySqliteFile>();
            (*overlay_file).base.pMethods = &OVERLAY_IO_METHODS;
            (*overlay_file).handle = Box::into_raw(Box::new(OverlayHandle {
                overlay: &state.overlay as *const Mutex<OverlayStore>,
                lock_level: ffi::SQLITE_LOCK_NONE,
                read_only: (flags & ffi::SQLITE_OPEN_READWRITE) == 0,
            }));
            if !actual.is_null() {
                *actual = flags;
            }
            return ffi::SQLITE_OK;
        }
        match (*state.base).xOpen {
            Some(open) => open(state.base, name, file, flags, actual),
            None => ffi::SQLITE_CANTOPEN,
        }
    }
}

unsafe extern "C" fn stage_delete(vfs: *mut ffi::sqlite3_vfs, name: *const c_char, sync: c_int) -> c_int {
    unsafe {
        let state = &*vfs.cast::<RecoveryVfs<'_>>();
        if !state.permits(name) { return ffi::SQLITE_IOERR; }
        if state.matches(name, 0) {
            state.denied.store(true, Ordering::Relaxed);
            return ffi::SQLITE_IOERR;
        }
        match (*state.base).xDelete {
            Some(delete) => delete(state.base, name, sync),
            None => ffi::SQLITE_IOERR,
        }
    }
}

unsafe extern "C" fn stage_access(vfs: *mut ffi::sqlite3_vfs, name: *const c_char,
    flags: c_int, result: *mut c_int) -> c_int {
    unsafe {
        let state = &*vfs.cast::<RecoveryVfs<'_>>();
        if !state.permits(name) {
            if !result.is_null() { *result = 0; }
            return ffi::SQLITE_IOERR;
        }
        if state.matches(name, 0) {
            if !result.is_null() { *result = 1; }
            return ffi::SQLITE_OK;
        }
        match (*state.base).xAccess {
            Some(access) => access(state.base, name, flags, result),
            None => ffi::SQLITE_IOERR,
        }
    }
}

unsafe extern "C" fn stage_full_path(vfs: *mut ffi::sqlite3_vfs, name: *const c_char,
    capacity: c_int, output: *mut c_char) -> c_int {
    unsafe {
        let state = &*vfs.cast::<RecoveryVfs<'_>>();
        if !state.permits(name) {
            if capacity > 0 && !output.is_null() { *output = 0; }
            return ffi::SQLITE_CANTOPEN;
        }
        if state.matches(name, 0) {
            let bytes = state.allowed[0].as_bytes_with_nul();
            if output.is_null() || capacity <= 0 || bytes.len() > capacity as usize {
                return ffi::SQLITE_CANTOPEN;
            }
            ptr::copy_nonoverlapping(bytes.as_ptr().cast::<c_char>(), output, bytes.len());
            return ffi::SQLITE_OK;
        }
        let Some(full_path) = (*state.base).xFullPathname else { return ffi::SQLITE_CANTOPEN; };
        let code = full_path(state.base, name, capacity, output);
        if code == ffi::SQLITE_OK && !state.permits(output) { return ffi::SQLITE_CANTOPEN; }
        code
    }
}

unsafe extern "C" fn stage_no_extension(vfs: *mut ffi::sqlite3_vfs, _name: *const c_char) -> *mut c_void {
    unsafe { (*vfs.cast::<RecoveryVfs<'_>>()).denied.store(true, Ordering::Relaxed); }
    ptr::null_mut()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn file_digest(path: &Path) -> Result<(blake3::Hash, u64)> {
        let bytes = std::fs::read(path)?;
        Ok((blake3::hash(&bytes), bytes.len() as u64))
    }

    fn snapshot_hot_journal(source_db: &Path, target_dir: &Path) -> Result<(PathBuf, PathBuf)> {
        std::fs::create_dir_all(target_dir)?;
        std::fs::set_permissions(target_dir, std::fs::Permissions::from_mode(0o700))?;
        let target_db = target_dir.join("node.sqlite3");
        let target_journal = sidecar(&target_db, "-journal");
        std::fs::copy(source_db, &target_db)?;
        std::fs::copy(sidecar(source_db, "-journal"), &target_journal)?;
        Ok((target_db, target_journal))
    }

    #[test]
    fn journal_shape_admission_waits_for_writer_exclusion() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let node_dir = fixture.path().join("node");
        drop(super::super::Node::open(&node_dir)?);
        let db = node_dir.join("node.sqlite3");
        let mut writer = Connection::open(&db)?;
        let transaction = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let unrelated = fixture.path().join("unrelated");
        std::fs::write(&unrelated, b"unrelated fixture bytes")?;
        let journal = sidecar(&db, "-journal");
        std::fs::hard_link(&unrelated, &journal)?;

        let busy = super::super::Node::open(&node_dir).err().context("admitted a contended source")?;
        assert!(format!("{busy:#}").contains("node recovery source is busy"), "{busy:#}");
        assert!(crate::node_contention(&busy), "an expired admission wait is retryable contention");
        transaction.rollback()?;
        drop(writer);

        let invalid = super::super::Node::open(&node_dir).err().context("admitted a multiply linked journal")?;
        assert!(format!("{invalid:#}").contains("recovery journal must be a separate single-link regular file"), "{invalid:#}");
        assert_eq!(std::fs::read(&unrelated)?, b"unrelated fixture bytes");
        std::fs::rename(&journal, fixture.path().join("retained-journal-link"))?;
        drop(super::super::Node::open(&node_dir)?);

        // A writer stopped before its first journal sync leaves a zeroed
        // header (this shape is pupu's, after SIGTERM). SQLite never replays
        // it, so admission is not a recovery and is decided in place.
        let mut unsynced = vec![0u8; 4616];
        unsynced[12..16].copy_from_slice(&[0xd7, 0x2e, 0x63, 0x8b]);
        std::fs::write(&journal, &unsynced)?;
        assert!(!journal_hot(&journal, &db)?);
        drop(super::super::Node::open(&node_dir)?);
        Ok(())
    }

    #[test]
    fn private_sqlite_recovery_cannot_mutate_an_outside_database() -> Result<()> {
        let source_dir = tempfile::tempdir()?;
        let db = source_dir.path().canonicalize()?.join("node.sqlite3");
        let connection = Connection::open(&db)?;
        connection.execute_batch("CREATE TABLE anchor(value TEXT); INSERT INTO anchor VALUES('orig');")?;
        connection.close().map_err(|(_, error)| error)?;
        let source_before = std::fs::read(&db)?;

        let unrelated = tempfile::tempdir()?;
        let outside = unrelated.path().join("unrelated.sqlite");
        let other = Connection::open(&outside)?;
        other.execute_batch("CREATE TABLE marker(value TEXT); INSERT INTO marker VALUES('keep');")?;
        other.close().map_err(|(_, error)| error)?;
        let before = std::fs::read(&outside)?;

        let stage = tempfile::tempdir()?;
        let stage_dir = stage.path().canonicalize()?;
        let virtual_db = stage_dir.join("node.sqlite3");
        let source = SqliteSource::open(&db, true)?;
        source.lock_exclusive()?;
        let (base_size, _) = source.verified_identity()?;
        let restricted = RecoveryVfs::register(&source, base_size, &virtual_db, &stage_dir)?;
        let connection = Connection::open_with_flags_and_vfs(
            &virtual_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            restricted.name.to_str()?,
        )?;
        // Writes inside the CoW overlay stay confined and never touch the source.
        connection.execute("UPDATE anchor SET value='overlay-only'", [])?;
        let attempted = connection
            .execute(
                "ATTACH DATABASE CAST(?1 AS TEXT) AS external",
                [outside.as_os_str().as_bytes()],
            )
            .and_then(|_| connection.execute("UPDATE external.marker SET value='changed'", []));
        assert!(attempted.is_err());
        connection.close().map_err(|(_, error)| error)?;
        assert!(restricted.denied.load(Ordering::Relaxed));
        drop(restricted);
        drop(source);

        assert_eq!(std::fs::read(&db)?, source_before);
        assert_eq!(std::fs::read(&outside)?, before);
        assert!(!sidecar(&outside, "-journal").exists());
        Ok(())
    }

    #[test]
    fn large_db_hot_journal_recovery_uses_cow_overlay_without_full_copy() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let seed_dir = fixture.path().join("seed-node");
        drop(super::super::Node::open(&seed_dir)?);
        let seed_db = seed_dir.join("node.sqlite3");

        // Populate a real >16 MiB Node database so a full-DB copy is unmistakably larger
        // than the hot rollback journal and dirty overlay pages.
        let writer = Connection::open(&seed_db)?;
        writer.execute_batch("PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;")?;
        {
            let mut stmt = writer.prepare("INSERT INTO objects(digest, bytes) VALUES(?1, ?2)")?;
            for idx in 0u32..288 {
                let mut blob = vec![(idx % 251) as u8; 64 * 1024];
                blob[..4].copy_from_slice(&idx.to_le_bytes());
                stmt.execute(rusqlite::params![format!("seed-obj-{idx:04}"), blob])?;
            }
        }
        let db_len = std::fs::metadata(&seed_db)?.len();
        assert!(db_len >= 16 * 1024 * 1024, "expected >=16 MiB test db, got {db_len}");

        // Force SQLite to sync a genuine hot rollback journal and spill dirty pages
        // (including deleting the installation key from meta) onto the main db file.
        writer.execute_batch("PRAGMA cache_size = 2; BEGIN IMMEDIATE;")?;
        writer.execute("DELETE FROM meta WHERE k = 'installation'", [])?;
        for idx in 0u32..6 {
            let blob = vec![0xA5u8; 4096];
            writer.execute(
                "INSERT INTO objects(digest, bytes) VALUES(?1, ?2)",
                rusqlite::params![format!("uncommitted-{idx}"), blob],
            )?;
        }
        let crashed_dir = fixture.path().join("crashed-node");
        let (crashed_db, crashed_journal) = snapshot_hot_journal(&seed_db, &crashed_dir)?;
        writer.execute_batch("ROLLBACK;")?;
        writer.close().map_err(|(_, error)| error)?;

        assert!(journal_hot(&crashed_journal, &crashed_db)?, "expected a hot rollback journal");
        assert!(
            validate_immutable(&crashed_db).is_err(),
            "dirty crashed main db should fail immutable validation before rollback"
        );

        let before_db = file_digest(&crashed_db)?;
        let before_journal = file_digest(&crashed_journal)?;
        let stage_parent = tempfile::tempdir()?;
        let (journal_bytes, overlay_bytes) =
            recover_private_in(&crashed_db, Some(stage_parent.path()))?;

        // (a) Original db and -journal are byte-for-byte untouched by private recovery.
        assert_eq!(file_digest(&crashed_db)?, before_db);
        assert_eq!(file_digest(&crashed_journal)?, before_journal);
        // (b) Staged bytes stay in the journal/dirty-page order of magnitude, never a full copy.
        assert!(
            journal_bytes > 0 && overlay_bytes > 0,
            "journal_bytes={journal_bytes}, overlay_bytes={overlay_bytes}"
        );
        let staged_total = journal_bytes + overlay_bytes;
        assert!(
            staged_total < 1024 * 1024 && staged_total * 16 < before_db.1,
            "staged bytes ({staged_total}) must stay far below main db size ({})",
            before_db.1
        );
        assert!(
            std::fs::read_dir(stage_parent.path())?.next().is_none(),
            "recovery stage directory must be cleaned up"
        );

        // (c) The start's rollback restores the committed state; Node::open accepts it.
        super::super::Node::roll_back_interrupted_write(&crashed_dir)?;
        assert!(!crashed_journal.exists() && validate_immutable(&crashed_db).is_ok());
        let node = super::super::Node::open(&crashed_dir)?;
        drop(node);
        assert!(!crashed_journal.exists(), "in-place rollback should remove DELETE journal");
        let reopened = Connection::open_with_flags(&crashed_db, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let committed_count: i64 = reopened.query_row(
            "SELECT count(*) FROM objects WHERE digest LIKE 'seed-obj-%'",
            [],
            |r| r.get(0),
        )?;
        let uncommitted_count: i64 = reopened.query_row(
            "SELECT count(*) FROM objects WHERE digest LIKE 'uncommitted-%'",
            [],
            |r| r.get(0),
        )?;
        let installation_rows: i64 = reopened.query_row(
            "SELECT count(*) FROM meta WHERE k = 'installation'",
            [],
            |r| r.get(0),
        )?;
        assert_eq!(committed_count, 288);
        assert_eq!(uncommitted_count, 0);
        assert_eq!(installation_rows, 1);
        Ok(())
    }

    #[test]
    fn invalid_db_with_hot_journal_is_rejected_without_mutating_source() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let seed_dir = fixture.path().join("foreign-seed");
        std::fs::create_dir_all(&seed_dir)?;
        let seed_db = seed_dir.join("node.sqlite3");

        let writer = Connection::open(&seed_db)?;
        writer.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL;
             CREATE TABLE foreign_data(id INTEGER PRIMARY KEY, payload BLOB);
             INSERT INTO foreign_data VALUES(1, zeroblob(8192));",
        )?;
        writer.execute_batch("PRAGMA cache_size = 2; BEGIN IMMEDIATE;")?;
        for idx in 2..8 {
            writer.execute(
                "INSERT INTO foreign_data VALUES(?1, zeroblob(4096))",
                [idx],
            )?;
        }
        let foreign_dir = fixture.path().join("foreign-crashed");
        let (foreign_db, foreign_journal) = snapshot_hot_journal(&seed_db, &foreign_dir)?;
        writer.execute_batch("ROLLBACK;")?;
        writer.close().map_err(|(_, error)| error)?;

        assert!(journal_hot(&foreign_journal, &foreign_db)?);
        let before_db = std::fs::read(&foreign_db)?;
        let before_journal = std::fs::read(&foreign_journal)?;

        let rejected = super::super::Node::open(&foreign_dir)
            .err()
            .context("admitted a foreign database with a hot journal")?;
        assert!(
            format!("{rejected:#}").contains("unrecognized node installation"),
            "{rejected:#}"
        );
        assert_eq!(std::fs::read(&foreign_db)?, before_db);
        assert_eq!(std::fs::read(&foreign_journal)?, before_journal);
        Ok(())
    }

    #[test]
    fn overlay_store_block_boundaries_truncate_and_short_read() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let db = fixture.path().join("base.bin");
        let initial_len = OVERLAY_BLOCK_SIZE * 3 + 500;
        let original: Vec<u8> = (0..initial_len).map(|i| ((i * 31 + 7) % 251) as u8).collect();
        std::fs::write(&db, &original)?;

        let source = SqliteSource::open(&db, true)?;
        source.lock_exclusive()?;
        let (base_size, _) = source.verified_identity()?;
        let stage = tempfile::tempdir()?;
        let mut store = OverlayStore::new(&source as *const SqliteSource, base_size, stage.path());

        // Cross-block unaligned write spanning blocks 0, 1 and 2.
        let write_offset = 3000u64;
        let payload: Vec<u8> = (0..6000).map(|i| ((i * 13 + 3) % 239) as u8).collect();
        assert_eq!(store.write(write_offset, &payload), ffi::SQLITE_OK);

        // Read back full range covering untouched prefix, overlaid middle, and untouched suffix.
        let mut full = vec![0xEEu8; initial_len];
        assert_eq!(store.read(0, &mut full), ffi::SQLITE_OK);
        let mut expected = original.clone();
        expected[write_offset as usize..write_offset as usize + payload.len()]
            .copy_from_slice(&payload);
        assert_eq!(full, expected);

        // Partial-block write inside block 2 preserves both surrounding base and overlay bytes.
        assert_eq!(store.write(9500, b"PATCH!"), ffi::SQLITE_OK);
        expected[9500..9506].copy_from_slice(b"PATCH!");
        let mut check = vec![0u8; 64];
        assert_eq!(store.read(9480, &mut check), ffi::SQLITE_OK);
        assert_eq!(&check[..], &expected[9480..9544]);

        // Truncate mid-block inside block 1, then check short read zero-filling.
        let trunc_len = (OVERLAY_BLOCK_SIZE + 1200) as u64;
        assert_eq!(store.truncate(trunc_len), ffi::SQLITE_OK);
        assert_eq!(store.logical_size, trunc_len);

        let mut short_buf = vec![0xFFu8; 2000];
        assert_eq!(
            store.read(trunc_len - 500, &mut short_buf),
            ffi::SQLITE_IOERR_SHORT_READ
        );
        assert_eq!(&short_buf[..500], &expected[(trunc_len as usize - 500)..trunc_len as usize]);
        assert!(short_buf[500..].iter().all(|&b| b == 0), "short read tail must be zeroed");

        // Read completely past EOF returns SQLITE_IOERR_SHORT_READ with full zero-fill.
        let mut past_eof = vec![0xCCu8; 128];
        assert_eq!(store.read(trunc_len + 100, &mut past_eof), ffi::SQLITE_IOERR_SHORT_READ);
        assert!(past_eof.iter().all(|&b| b == 0));

        // Extending past the truncated boundary must zero-fill the gap rather than
        // resurrecting discarded bytes from the underlying source file.
        let ext_offset = (OVERLAY_BLOCK_SIZE * 2 + 100) as u64;
        assert_eq!(store.write(ext_offset, b"TAIL"), ffi::SQLITE_OK);
        let mut gap = vec![0xAAu8; (ext_offset - trunc_len) as usize + 4];
        assert_eq!(store.read(trunc_len, &mut gap), ffi::SQLITE_OK);
        assert!(gap[..(ext_offset - trunc_len) as usize].iter().all(|&b| b == 0));
        assert_eq!(&gap[(ext_offset - trunc_len) as usize..], b"TAIL");

        drop(store);
        drop(source);
        // The underlying source file must never be mutated.
        assert_eq!(std::fs::read(&db)?, original);
        Ok(())
    }

    #[test]
    fn cow_recovery_refuses_wal_and_extension_loading() -> Result<()> {
        let fixture = tempfile::tempdir()?;
        let node_dir = fixture.path().join("node");
        drop(super::super::Node::open(&node_dir)?);
        let db = node_dir.join("node.sqlite3");
        let original = std::fs::read(&db)?;

        let stage = tempfile::tempdir()?;
        let stage_dir = stage.path().canonicalize()?;
        let virtual_db = stage_dir.join("node.sqlite3");
        let source = SqliteSource::open(&db, true)?;
        source.lock_exclusive()?;
        let (base_size, _) = source.verified_identity()?;
        let restricted = RecoveryVfs::register(&source, base_size, &virtual_db, &stage_dir)?;

        // Attempting WAL mode on the CoW connection cannot enable WAL or create sidecars.
        let conn = Connection::open_with_flags_and_vfs(
            &virtual_db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
            restricted.name.to_str()?,
        )?;
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        assert_ne!(mode.to_ascii_lowercase(), "wal");
        conn.close().map_err(|(_, error)| error)?;
        assert!(!sidecar(&virtual_db, "-wal").exists());
        assert!(!sidecar(&virtual_db, "-shm").exists());

        // Direct WAL open through the VFS must fail and set the sticky denied flag.
        let mut fake_file: OverlaySqliteFile = unsafe { std::mem::zeroed() };
        let wal_name = c_path(&sidecar(&virtual_db, "-wal"))?;
        let open_code = unsafe {
            stage_open(
                restricted.raw.get(),
                wal_name.as_ptr(),
                (&mut fake_file as *mut OverlaySqliteFile).cast(),
                ffi::SQLITE_OPEN_READWRITE | ffi::SQLITE_OPEN_WAL,
                ptr::null_mut(),
            )
        };
        assert_eq!(open_code, ffi::SQLITE_CANTOPEN);
        assert!(restricted.denied.load(Ordering::Relaxed));

        // Direct extension loading through xDlOpen must return null and set denied.
        restricted.denied.store(false, Ordering::Relaxed);
        let ext_name = CString::new("libevil.so")?;
        let dl = unsafe { stage_no_extension(restricted.raw.get(), ext_name.as_ptr()) };
        assert!(dl.is_null());
        assert!(restricted.denied.load(Ordering::Relaxed));

        drop(restricted);
        drop(source);

        // Node::open also rejects pre-existing -wal sidecars without modifying files.
        let wal_sidecar = sidecar(&db, "-wal");
        std::fs::write(&wal_sidecar, b"wal-bytes")?;
        let rejected = super::super::Node::open(&node_dir)
            .err()
            .context("admitted a database with WAL sidecar")?;
        assert!(
            format!("{rejected:#}").contains("rollback admission does not ignore WAL sidecars"),
            "{rejected:#}"
        );
        assert_eq!(std::fs::read(&db)?, original);
        assert_eq!(std::fs::read(&wal_sidecar)?, b"wal-bytes");
        Ok(())
    }
}
