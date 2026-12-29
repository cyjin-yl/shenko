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
        self.checked_permit(file, turn)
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

/// Same-process callers open separate descriptors on one lock file; they
/// contend like separate processes. A bounded observer must wait only its own
/// budget, release must wake queued writers in order without a lost wakeup,
/// and a bounded timeout must not leave a ticket that blocks later callers.
#[cfg(all(test, any(unix, windows)))]
#[test]
fn same_process_open_descriptors_release_in_order_and_bound_observers() {
    use std::{sync::mpsc, thread, time::Duration};

    let root = std::env::temp_dir().join(format!("shenko-queue-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&root).unwrap();
    let domain = InstallationDomain::open(&root).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let queued = |count| {
        while TURNS.lock().unwrap().iter().filter(|id| ***id == domain.identity).count() < count {
            assert!(Instant::now() < deadline, "waiter failed to queue");
            thread::sleep(Duration::from_millis(1));
        }
    };
    thread::scope(|scope| {
        let held = domain.acquire().unwrap();
        let (tx, rx) = mpsc::channel();
        let first_tx = tx.clone();
        let first_domain = InstallationDomain::open(&root).unwrap();
        let first = scope.spawn(move || {
            let _permit = first_domain.acquire().unwrap();
            first_tx.send("first").unwrap();
        });
        queued(2);
        let second_tx = tx.clone();
        let second_domain = InstallationDomain::open(&root).unwrap();
        let second = scope.spawn(move || {
            let _permit = second_domain.acquire().unwrap();
            second_tx.send("second").unwrap();
        });
        queued(3);
        let started = Instant::now();
        assert!(domain.try_acquire_until(Instant::now() + Duration::from_millis(50)).unwrap().is_none());
        assert!(started.elapsed() < Duration::from_secs(2), "bounded observer blocked on the file lock");
        drop(held);
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "first");
        assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "second");
        first.join().unwrap();
        second.join().unwrap();
    });
    assert!(domain.try_acquire().unwrap().is_some());
    std::fs::remove_dir_all(root).unwrap();
}
