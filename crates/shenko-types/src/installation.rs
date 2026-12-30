//! Physical installation coordination shared by Store, Node and handoff.
//!
//! The stable lock file lives outside SQLite and generation copies. Holding
//! it grants no primary authority or permission to send. Callers still verify
//! their selected route and original invocation under this exclusion. Nested
//! work borrows the original permit explicitly; there is no thread-local or
//! process-local reentrancy exemption.
use std::{
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::Instant,
};

pub const MUTATION_LOCK_FILENAME: &str = ".shenko-installation-mutation.lock";
/// Cross-process commit-phase lock. Held only while a writer has released the
/// mutation permit for its durable commit; ordinary writers in other processes
/// wait on it, while the bounded observation ignores it.
pub const COMMIT_LOCK_FILENAME: &str = ".shenko-installation-commit.lock";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    volume: u64,
    file: u64,
}

// File locks exclude other processes but do not queue a nonblocking
// observer. Keep one turn per local caller until its actual file unlock.
// No filesystem call runs under this mutex. Tickets exist only while in use.
static TURNS: Mutex<Vec<Arc<FileIdentity>>> = Mutex::new(Vec::new());
static RELEASED: Condvar = Condvar::new();
// Store writers may release the exclusive permit while SQLite finishes a
// slow durable COMMIT. Unbounded permit acquirers wait here first, so they
// never take the permit just to block on the Store connection; the bounded
// observation (try_acquire_until) still acquires the permit during the commit.
static COMMITTING: Mutex<Vec<FileIdentity>> = Mutex::new(Vec::new());
static COMMITTED: Condvar = Condvar::new();

#[derive(Debug)]
struct LocalTurn(Arc<FileIdentity>);

impl LocalTurn {
    fn take(root: FileIdentity, deadline: Option<Instant>) -> Option<Self> {
        let mut queue = TURNS.lock().unwrap_or_else(|err| err.into_inner());
        let ticket = Arc::new(root);
        let first = |q: &[Arc<FileIdentity>]| q.iter().position(|id| **id == root);
        let waiting = |q: &mut Vec<Arc<FileIdentity>>| {
            first(q).is_some_and(|head| !Arc::ptr_eq(&q[head], &ticket))
        };
        if let Some(end) = deadline && let Some(head) = first(&queue) {
            // Only the bounded observation waits ahead of queued writers.
            // The current holder is never displaced.
            let remaining = end.checked_duration_since(Instant::now())?;
            queue.insert(head + 1, ticket.clone());
            let (mut queue, timeout) = RELEASED.wait_timeout_while(queue, remaining, waiting)
                .unwrap_or_else(|err| err.into_inner());
            if timeout.timed_out() || Instant::now() >= end {
                queue.retain(|id| !Arc::ptr_eq(id, &ticket));
                RELEASED.notify_all();
                return None;
            }
        } else {
            queue.push(ticket.clone());
            drop(RELEASED.wait_while(queue, waiting).unwrap_or_else(|err| err.into_inner()));
        }
        Some(Self(ticket))
    }
}

impl Drop for LocalTurn {
    fn drop(&mut self) {
        let mut queue = TURNS.lock().unwrap_or_else(|err| err.into_inner());
        queue.retain(|id| !Arc::ptr_eq(id, &self.0));
        if !queue.is_empty() { RELEASED.notify_all(); }
    }
}

#[derive(Debug, Clone)]
pub struct InstallationDomain {
    root: PathBuf,
    identity: FileIdentity,
}

/// One owned, non-cloneable installation reservation. The descriptor stays
/// owned until Drop; a physical writer receives this exact ownership value.
#[derive(Debug)]
pub struct InstallationPermit {
    domain: InstallationDomain,
    file: File,
    // Field order releases the descriptor before handing on its local turn.
    _turn: LocalTurn,
}

impl InstallationDomain {
    pub fn open(root: &Path) -> io::Result<Self> {
        let directory = open_directory(root)?;
        let domain = Self {
            root: root.canonicalize()?,
            identity: identity(&directory)?,
        };
        domain.validate_root()?;
        Ok(domain)
    }

    /// Resolve physical coordination for the standard Store/CAS paths. Sharing
    /// a CAS retains this permit even for detached data copies. The Ledger
    /// separately checks whether a mutation has current software-slot authority;
    /// this physical reservation never supplies that authority by itself.
    pub fn for_store(db: &Path, cas: &Path) -> io::Result<Option<Self>> {
        if db.file_name().is_none_or(|name| name != "shenko.db")
            || cas.file_name().is_none_or(|name| name != "cas")
        {
            return Ok(None);
        }
        cas.parent().map(Self::open).transpose()
    }

    pub fn for_node(dir: &Path) -> io::Result<Option<Self>> {
        if dir.file_name().is_none_or(|name| name != "node") {
            return Ok(None);
        }
        dir.parent().map(Self::open).transpose()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Compare existing physical directories without acquiring a mutation
    /// permit or creating a lock file. Path aliases may name the same object;
    /// installation permits retain their stricter original path validation.
    pub fn validate_same_root(&self, other: &Self) -> io::Result<()> {
        self.validate_root()?;
        other.validate_root()?;
        if self.identity != other.identity {
            return Err(io::Error::other("directories have different physical identities"));
        }
        Ok(())
    }

    fn validate_root(&self) -> io::Result<()> {
        if identity(&open_directory(&self.root)?)? != self.identity {
            return Err(io::Error::other("installation root identity changed"));
        }
        Ok(())
    }

    fn lock_file(&self) -> io::Result<File> {
        self.validate_root()?;
        let file = open_lock(&self.root.join(MUTATION_LOCK_FILENAME), true)?;
        validate_regular_lock(&file)?;
        Ok(file)
    }

    fn commit_file(&self) -> io::Result<File> {
        self.validate_root()?;
        let file = open_lock(&self.root.join(COMMIT_LOCK_FILENAME), true)?;
        validate_regular_lock(&file)?;
        Ok(file)
    }

    /// 仅锁竞争返回 None。文件或安装身份校验失败必须直接传给调用方。
    pub fn try_acquire(&self) -> io::Result<Option<InstallationPermit>> {
        self.try_acquire_until(Instant::now())
    }

    /// Wait only for the local turn. An external holder still returns busy
    /// immediately; never put a deadline-bound caller in a blocking file lock.
    pub fn try_acquire_until(&self, deadline: Instant) -> io::Result<Option<InstallationPermit>> {
        let file = self.lock_file()?;
        let Some(turn) = LocalTurn::take(self.identity, Some(deadline)) else { return Ok(None) };
        match file.try_lock() {
            Ok(()) => self.checked_permit(file, turn).map(Some),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    pub fn acquire(&self) -> io::Result<InstallationPermit> {
        loop {
            {
                let mut committing = COMMITTING.lock().unwrap_or_else(|error| error.into_inner());
                while committing.contains(&self.identity) {
                    committing = COMMITTED.wait(committing).unwrap_or_else(|error| error.into_inner());
                }
            }
            let file = self.lock_file()?;
            let turn = LocalTurn::take(self.identity, None)
                .ok_or_else(|| io::Error::other("installation queue closed without granting a turn"))?;
            // std owns the platform implementation: flock on Unix and a real
            // LockFileEx reservation on Windows. Unsupported backends return an
            // error; no platform receives an unlocked successful capability.
            loop {
                match file.lock() {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(error),
                }
            }
            let permit = self.checked_permit(file, turn)?;
            // A previous holder may have entered its commit phase after our
            // wait but before we obtained the permit. Yield the permit so the
            // bounded observation can take it, then wait for the commit.
            if COMMITTING.lock().unwrap_or_else(|error| error.into_inner()).contains(&self.identity) {
                drop(permit);
                continue;
            }
            // Another process may be in its commit phase: the mutation permit
            // is released there so the bounded renewal can acquire it. Yield
            // the permit and wait for that commit to retire before an ordinary
            // writer takes it, so it cannot hold the permit while blocking on
            // the committing transaction.
            if self.commit_in_progress()? {
                drop(permit);
                self.wait_for_commit()?;
                continue;
            }
            return Ok(permit);
        }
    }

    /// Re-acquire the exclusive permit for the owner of an open yield phase.
    /// Ordinary acquirers wait on that phase, but its owner must take the
    /// permit back; it still waits for a bounded observer (the renewal) that
    /// acquired the permit meanwhile.
    pub fn acquire_after_yield(&self) -> io::Result<InstallationPermit> {
        let file = self.lock_file()?;
        let turn = LocalTurn::take(self.identity, None)
            .ok_or_else(|| io::Error::other("installation queue closed without granting a turn"))?;
        loop {
            match file.lock() {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        self.checked_permit(file, turn)
    }

    fn commit_in_progress(&self) -> io::Result<bool> {
        let file = self.commit_file()?;
        match file.try_lock() {
            Ok(()) => {
                let _ = file.unlock();
                Ok(false)
            }
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(error)) => Err(error),
        }
    }

    fn wait_for_commit(&self) -> io::Result<()> {
        let file = self.commit_file()?;
        loop {
            match file.lock() {
                Ok(()) => break,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
        let _ = file.unlock();
        Ok(())
    }

    fn checked_permit(&self, file: File, turn: LocalTurn) -> io::Result<InstallationPermit> {
        let permit = InstallationPermit {
            domain: self.clone(),
            file,
            _turn: turn,
        };
        permit.validate(self)?;
        Ok(permit)
    }
}

impl InstallationPermit {
    pub fn root(&self) -> &Path {
        self.domain.root()
    }

    /// Release the exclusive permit while the caller finishes a durable
    /// commit. The commit phase is registered before the descriptor unlock and
    /// local turn hand-off, so unbounded acquirers wait on the condition
    /// variable instead of taking the permit and blocking on the connection;
    /// the bounded observation (renewal) may still acquire it meanwhile.
    pub fn release_for_commit(self) -> InstallationCommit {
        let identity = self.domain.identity;
        let commit_file = self.domain.commit_file().ok();
        if let Some(file) = &commit_file {
            loop {
                match file.lock() {
                    Ok(()) => break,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
        }
        {
            let mut committing = COMMITTING.lock().unwrap_or_else(|error| error.into_inner());
            committing.push(identity);
        }
        // Field drop order releases the file descriptor before the local turn.
        drop(self);
        InstallationCommit { identity, commit_file }
    }

    /// Yield the exclusive permit while a reservation suspends but keeps its
    /// Store writer connection open. Registers the yield phase exactly like
    /// the commit phase so ordinary acquirers wait while the bounded renewal
    /// may still acquire the permit. Drop the returned guard only after the
    /// permit has been re-acquired with `acquire_after_yield`.
    pub fn suspend_for_yield(self) -> InstallationCommit {
        self.release_for_commit()
    }

    pub fn validate(&self, domain: &InstallationDomain) -> io::Result<()> {
        domain.validate_root()?;
        if self.domain.root != domain.root || self.domain.identity != domain.identity {
            return Err(io::Error::other(
                "permit belongs to another physical installation",
            ));
        }
        let named = open_lock(&domain.root.join(MUTATION_LOCK_FILENAME), false)?;
        validate_regular_lock(&named)?;
        if identity(&self.file)? != identity(&named)? {
            return Err(io::Error::other("installation lock file was replaced"));
        }
        Ok(())
    }
}

impl Drop for InstallationPermit {
    fn drop(&mut self) {
        // Closing the original owned descriptor is the final release even if
        // an explicit platform unlock fails. No cloned handle escapes it.
        let _ = self.file.unlock();
    }
}

/// The commit phase opened by [`InstallationPermit::release_for_commit`].
pub struct InstallationCommit {
    identity: FileIdentity,
    /// Held for the commit phase so ordinary writers in other processes wait
    /// on it; dropped after `Drop::drop` clears the local commit registry.
    commit_file: Option<File>,
}

impl Drop for InstallationCommit {
    fn drop(&mut self) {
        let mut committing = COMMITTING.lock().unwrap_or_else(|error| error.into_inner());
        if let Some(index) = committing.iter().rposition(|identity| *identity == self.identity) {
            committing.remove(index);
        }
        COMMITTED.notify_all();
        drop(committing);
        // Release the cross-process commit lock only after clearing the local
        // phase, so another process's ordinary writer waits for both.
        if let Some(file) = self.commit_file.take() {
            let _ = file.unlock();
        }
    }
}

fn open_directory(path: &Path) -> io::Result<File> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(io::Error::other(
            "installation root must be a nonsymlink directory",
        ));
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_DIRECTORY);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
        };
        options
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_dir() || is_reparse(&file)? {
        return Err(io::Error::other("installation root was replaced"));
    }
    Ok(file)
}

fn open_lock(path: &Path, create: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(create).create(create);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options
            .mode(0o600)
            .custom_flags(libc::O_CLOEXEC | libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
    }
    let file = options.open(path)?;
    if is_reparse(&file)? {
        return Err(io::Error::other("installation lock is a reparse point"));
    }
    Ok(file)
}

fn validate_regular_lock(file: &File) -> io::Result<()> {
    if !file.metadata()?.is_file() || links(file)? != 1 || is_reparse(file)? {
        return Err(io::Error::other(
            "installation lock must be one regular file with one link",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn identity(file: &File) -> io::Result<FileIdentity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    Ok(FileIdentity {
        volume: metadata.dev(),
        file: metadata.ino(),
    })
}
#[cfg(unix)]
fn links(file: &File) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(file.metadata()?.nlink())
}
#[cfg(unix)]
fn is_reparse(_file: &File) -> io::Result<bool> {
    Ok(false)
}

#[cfg(windows)]
fn information(
    file: &File,
) -> io::Result<windows_sys::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
    };
    let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
    // SAFETY: the file owns a live Windows handle and the output points to a
    // complete writable struct. The struct is read only after API success.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { info.assume_init() })
}
#[cfg(windows)]
fn identity(file: &File) -> io::Result<FileIdentity> {
    let info = information(file)?;
    Ok(FileIdentity {
        volume: u64::from(info.dwVolumeSerialNumber),
        file: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    })
}
#[cfg(windows)]
fn links(file: &File) -> io::Result<u64> {
    Ok(u64::from(information(file)?.nNumberOfLinks))
}
#[cfg(windows)]
fn is_reparse(file: &File) -> io::Result<bool> {
    Ok(information(file)?.dwFileAttributes
        & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
        != 0)
}

#[cfg(not(any(unix, windows)))]
fn identity(_file: &File) -> io::Result<FileIdentity> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "physical installation identity unavailable on this platform",
    ))
}
#[cfg(not(any(unix, windows)))]
fn links(_file: &File) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "physical installation identity unavailable on this platform",
    ))
}
#[cfg(not(any(unix, windows)))]
fn is_reparse(_file: &File) -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "physical installation identity unavailable on this platform",
    ))
}

#[cfg(all(test, any(unix, windows)))]
#[test]
fn bounded_observer_gets_next_turn_without_displacing_a_writer() {
    use std::{sync::mpsc, thread, time::Duration};

    let root = std::env::temp_dir().join(format!("shenko-turn-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let domain = InstallationDomain::open(&root).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let queued = |count| {
        while TURNS.lock().unwrap().iter().filter(|id| ***id == domain.identity).count() < count {
            assert!(Instant::now() < deadline, "writer failed to queue");
            thread::sleep(Duration::from_millis(1));
        }
    };
    thread::scope(|scope| {
        let held = domain.acquire().unwrap();
        let (tx, rx) = mpsc::channel();
        let writer = tx.clone();
        let other = InstallationDomain::open(&root).unwrap();
        scope.spawn(move || {
            let _permit = other.acquire().unwrap();
            writer.send("writer").unwrap();
        });
        queued(2);
        assert!(domain.try_acquire_until(Instant::now() + Duration::from_millis(10)).unwrap().is_none());
        let observer = InstallationDomain::open(&root).unwrap();
        scope.spawn(move || {
            let _permit = observer.try_acquire_until(deadline).unwrap().expect("observer starved");
            tx.send("observer").unwrap();
        });
        queued(3);
        assert!(rx.try_recv().is_err());
        drop(held);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "observer");
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "writer");
    });
    assert!(domain.try_acquire().unwrap().is_some());
    std::fs::remove_dir_all(root).unwrap();
}

/// The commit phase must let the bounded renewal cut in: while a writer holds
/// its durable commit open, a bounded observer still acquires the permit.
#[cfg(all(test, any(unix, windows)))]
#[test]
fn commit_phase_release_lets_bounded_observer_renew_while_writer_commits() {
    let root = std::env::temp_dir().join(format!("shenko-commit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let domain = InstallationDomain::open(&root).unwrap();
    let permit = domain.acquire().unwrap();
    // The writer enters its durable commit phase: the exclusive permit and
    // local turn are released, but the phase stays registered.
    let guard = permit.release_for_commit();
    let observer = InstallationDomain::open(&root).unwrap();
    assert!(
        observer.try_acquire().unwrap().is_some(),
        "bounded renewal must acquire the permit during the commit phase"
    );
    drop(guard);
    // Once the phase retires, ordinary acquisition works again.
    drop(domain.acquire().unwrap());
    std::fs::remove_dir_all(root).unwrap();
}

/// A normal unbounded writer must wait on the registered commit phase instead
/// of barging in behind the releasing writer.
#[cfg(all(test, any(unix, windows)))]
#[test]
fn commit_phase_release_makes_unbounded_writer_wait_until_commit_retires() {
    let root = std::env::temp_dir().join(format!("shenko-commit-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let domain = InstallationDomain::open(&root).unwrap();
    let permit = domain.acquire().unwrap();
    let guard = permit.release_for_commit();
    let waiting = InstallationDomain::open(&root).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let writer = std::thread::spawn(move || {
        tx.send("start").unwrap();
        let _permit = waiting.acquire().unwrap();
        tx.send("done").unwrap();
    });
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), "start");
    assert!(
        rx.recv_timeout(std::time::Duration::from_millis(300)).is_err(),
        "unbounded writer must wait while the commit phase is registered"
    );
    drop(guard);
    assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap(), "done");
    writer.join().unwrap();
    std::fs::remove_dir_all(root).unwrap();
}

/// Another process (a separate open file description) must see the commit
/// phase and wait for it, while the bounded observation can still acquire the
/// released mutation permit during that phase.
#[cfg(all(test, any(unix, windows)))]
#[test]
fn commit_phase_holds_a_cross_process_lock_while_bounded_observer_acquires() {
    let root = std::env::temp_dir().join(format!("shenko-commit-xproc-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let domain = InstallationDomain::open(&root).unwrap();
    // A second domain instance opens new file descriptions, so its locks
    // conflict with ours exactly as another process would.
    let other = InstallationDomain::open(&root).unwrap();
    let permit = domain.acquire().unwrap();
    let guard = permit.release_for_commit();
    assert!(
        other.commit_in_progress().unwrap(),
        "commit phase must be visible to another process"
    );
    assert!(
        other.try_acquire().unwrap().is_some(),
        "bounded observation must acquire the permit during the commit phase"
    );
    drop(guard);
    assert!(
        !other.commit_in_progress().unwrap(),
        "commit phase must clear when the guard retires"
    );
    std::fs::remove_dir_all(root).unwrap();
}
