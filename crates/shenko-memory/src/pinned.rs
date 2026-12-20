//! Pinned parent directories for document publication.
//!
//! A document path is replaced through one rename, but a rename only replaces
//! the last component: every directory above it is resolved again on every
//! call. A concurrent process that swaps a parent for a symlink would
//! otherwise redirect the staging write, the rename and the removal at
//! whatever the link now points to — the host's own file, not the document.
//!
//! This module opens each parent component once with `O_NOFOLLOW` and performs
//! staging, renaming and removal relative to that descriptor, so the directory
//! the checks verified is the directory the writes address.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Write as _};
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Open a directory only, never following a link at the final component.
const DIRECTORY_FLAGS: libc::c_int = libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// A document's parent directory, pinned open and resolved without following a
/// link at any component. The document's own name is kept beside it so every
/// operation below addresses the same directory the parent was verified in.
pub(crate) struct PinnedParent {
    directory: OwnedFd,
    name: Vec<u8>,
}

impl PinnedParent {
    /// Resolve `path` relative to `root`, opening every parent component with
    /// `O_NOFOLLOW`. A missing parent is created when `create` is set, so a
    /// first publication into a new topic directory works; for a removal it
    /// reports `None`, because a vanished parent means the document is gone
    /// and there is nothing left to remove.
    pub(crate) fn open(root: &Path, path: &Path, create: bool) -> io::Result<Option<Self>> {
        let name = path
            .file_name()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "document path has no file name")
            })?
            .as_bytes()
            .to_vec();
        let mut directory = open_directory(root)?;
        for component in path.parent().into_iter().flat_map(Path::components) {
            let bytes = component.as_os_str().as_bytes().to_vec();
            match openat_child(&directory, &bytes, libc::O_RDONLY | DIRECTORY_FLAGS) {
                Ok(next) => directory = next,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(None);
                    }
                    mkdirat_child(&directory, &bytes)?;
                    directory = openat_child(&directory, &bytes, libc::O_RDONLY | DIRECTORY_FLAGS)?;
                }
                Err(error) => return Err(error),
            }
        }
        Ok(Some(Self { directory, name }))
    }

    /// The bytes this path holds, or `None` when it holds nothing readable:
    /// absent, or a link the rename is allowed to replace.
    pub(crate) fn read(&self) -> io::Result<Option<Vec<u8>>> {
        let mut file = match self.open_child(&self.name, libc::O_RDONLY | libc::O_NOFOLLOW) {
            Ok(file) => file,
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ELOOP) =>
            {
                return Ok(None)
            }
            Err(error) => return Err(error),
        };
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut file, &mut bytes)?;
        Ok(Some(bytes))
    }

    /// Read a regular file at this pinned path, returning `None` only when
    /// absent and rejecting a symlink or non-regular entry without following it.
    pub(crate) fn read_regular(&self) -> io::Result<Option<Vec<u8>>> {
        let mut file = match self.open_child(&self.name, libc::O_RDONLY | libc::O_NOFOLLOW) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if !file.metadata()?.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "memory path is not a regular file",
            ));
        }
        let mut bytes = Vec::new();
        io::Read::read_to_end(&mut file, &mut bytes)?;
        Ok(Some(bytes))
    }

    /// Replace the path with `bytes` through one staging rename. The staging
    /// name belongs to this surface alone: a file left there by an interrupted
    /// publication is removed first, so a crash never blocks the next one, and
    /// a failed write removes its own staging file before returning.
    pub(crate) fn write_staged(&self, bytes: &[u8]) -> io::Result<()> {
        let staged = staging_name(&self.name);
        let _ = self.unlink(&staged);
        let result = self.write_staged_exact(&staged, bytes);
        if result.is_err() {
            let _ = self.unlink(&staged);
        }
        result
    }

    fn write_staged_exact(&self, staged: &[u8], bytes: &[u8]) -> io::Result<()> {
        let flags =
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        let mut file = self.open_child(staged, flags)?;
        let result = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                // The rename is what makes the bytes the path: it is the only
                // operation that replaces the document itself, and it never
                // follows the path it replaces.
                renameat(&self.directory, staged, &self.name)
            });
        drop(file);
        result
    }

    /// Remove the path, when it is a regular file. A missing path is already
    /// removed; a link or a directory there is an error, never followed.
    pub(crate) fn remove(&self) -> io::Result<()> {
        match self.open_child(&self.name, libc::O_RDONLY | libc::O_NOFOLLOW) {
            Ok(file) => {
                if !file.metadata()?.is_file() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "document path is not a regular file",
                    ));
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error),
        }
        self.unlink(&self.name)
    }

    fn open_child(&self, name: &[u8], flags: libc::c_int) -> io::Result<File> {
        let descriptor = openat_child(&self.directory, name, flags)?;
        Ok(unsafe { File::from_raw_fd(descriptor.into_raw_fd()) })
    }

    fn unlink(&self, name: &[u8]) -> io::Result<()> {
        let name = CString::new(name)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "staging name has a NUL"))?;
        let result =
            unsafe { libc::unlinkat(self.directory.as_raw_fd(), name.as_ptr(), /* flags */ 0) };
        if result == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// The private file a publication writes before it replaces the path, so the
/// path itself is only ever replaced, never followed or truncated in place.
fn staging_name(name: &[u8]) -> Vec<u8> {
    let mut staged = Vec::with_capacity(name.len() + ".shenko-publish".len() + 1);
    staged.push(b'.');
    staged.extend_from_slice(name);
    staged.extend_from_slice(b".shenko-publish");
    staged
}

/// Open `root` as a directory descriptor, never following a link.
fn open_directory(root: &Path) -> io::Result<OwnedFd> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(DIRECTORY_FLAGS)
        .open(root)?;
    Ok(file.into())
}

fn openat_child(directory: &OwnedFd, name: &[u8], flags: libc::c_int) -> io::Result<OwnedFd> {
    let name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component has a NUL"))?;
    let descriptor = unsafe { libc::openat(directory.as_raw_fd(), name.as_ptr(), flags, 0o644) };
    if descriptor < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `openat` returned a fresh descriptor this call owns.
    Ok(unsafe { OwnedFd::from_raw_fd(descriptor) })
}

fn mkdirat_child(directory: &OwnedFd, name: &[u8]) -> io::Result<()> {
    let name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component has a NUL"))?;
    let result = unsafe { libc::mkdirat(directory.as_raw_fd(), name.as_ptr(), 0o755) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn renameat(directory: &OwnedFd, from: &[u8], to: &[u8]) -> io::Result<()> {
    let from = CString::new(from).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidInput, "staging name has a NUL")
    })?;
    let to = CString::new(to)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path component has a NUL"))?;
    let result = unsafe { libc::renameat(directory.as_raw_fd(), from.as_ptr(), directory.as_raw_fd(), to.as_ptr()) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}