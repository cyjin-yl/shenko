//! A/B slots: self-contained generation directories.
//!
//! A slot is a complete installation copy: the ledger database, the content
//! store, the managed home and the memory repository. The live generation is
//! the one named by the route authority that the activation selector points
//! at; the previous slot is retained so a rollback has a runnable old closure.
//!
//! The copy uses the SQLite backup API: copying the live database file of a
//! running WAL database is not a consistent transaction snapshot.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, DatabaseName};
use serde::{Deserialize, Serialize};
use shenko_store::StorePublication;

use shenko_types::ids::RuntimeGeneration;
use shenko_types::object::Digest;

/// The ledger database file inside a slot.
pub const SLOT_DB_FILENAME: &str = "shenko.db";

/// The slot descriptor inside a slot directory.
pub const SLOT_MANIFEST_FILENAME: &str = "slot.json";

/// The directory that names the live slot of an installation.
pub const CURRENT_SLOT_FILENAME: &str = "current-slot";

/// Where the generations of one installation live.
#[derive(Debug, Clone)]
pub struct SlotLayout {
    /// The installation's data directory.
    pub data_dir: PathBuf,
}

impl SlotLayout {
    pub fn new(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            data_dir: data_dir.into(),
        }
    }

    /// The directory of one generation.
    pub fn slot_dir(&self, generation: &RuntimeGeneration) -> PathBuf {
        self.data_dir
            .join("versions")
            .join(sanitize_generation(generation))
    }

    /// A rollback reinstalls old program bytes over a fresh state incarnation.
    /// The retired slot still proves its historical handoff and is never overwritten.
    pub(crate) fn rollback_slot_dir(&self, generation: &RuntimeGeneration, request: shenko_types::ids::EntityId) -> PathBuf {
        self.data_dir.join("versions").join(format!("{}-rollback-{request}", sanitize_generation(generation)))
    }

    /// The pointer file that names the live slot.
    pub fn current_slot_file(&self) -> PathBuf {
        self.data_dir.join(CURRENT_SLOT_FILENAME)
    }
}

/// One generation's directory: program artifact plus its own state copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlotManifest {
    pub schema_version: u32,
    pub generation: String,
    /// The shared content store of the installation. Every generation of
    /// one installation reads and writes the same CAS; it is never copied
    /// with a slot.
    pub cas_dir: String,
    /// The candidate program of this generation, if it was built.
    pub artifact_path: Option<String>,
    pub artifact_digest: Option<Digest>,
    /// The ledger watermark this slot was copied at.
    pub copied_through_seq: Option<u64>,
    pub created_at: String,
}

impl SlotManifest {
    pub const SCHEMA_VERSION: u32 = 1;
}

/// One A/B slot: a runtime generation with its artifact and its state copy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbSlot {
    pub generation: RuntimeGeneration,
    /// The slot directory. It holds the database, the content store and the
    /// managed workspaces of this generation.
    pub slot_dir: PathBuf,
    pub db_path: PathBuf,
    /// The shared content store of the installation.
    pub cas_dir: PathBuf,
    /// The candidate program of this generation, if it was built.
    pub artifact_path: Option<PathBuf>,
    pub artifact_digest: Option<Digest>,
    /// True for the slot that currently holds the control authority.
    pub is_active: bool,
}

impl AbSlot {
    pub fn manifest(&self) -> SlotManifest {
        SlotManifest {
            schema_version: SlotManifest::SCHEMA_VERSION,
            generation: self.generation.0.clone(),
            cas_dir: self.cas_dir.to_string_lossy().to_string(),
            artifact_path: self
                .artifact_path
                .as_ref()
                .map(|path| path.to_string_lossy().to_string()),
            artifact_digest: self.artifact_digest.clone(),
            copied_through_seq: None,
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        }
    }
}

/// Errors of the slot operations.
#[derive(Debug, thiserror::Error)]
pub enum SlotError {
    #[error("slot {0} does not exist")]
    MissingSlot(String),
    #[error("slot directory {0} already exists")]
    SlotExists(String),
    #[error("copy source {0} is no longer the selected generation")]
    SourceNotSelected(PathBuf),
    #[error("source selection changed during private slot preparation; retained copy path: {0}")]
    SourceChanged(PathBuf),
    #[error("could not create staging path {0}: {1}")]
    Staging(PathBuf, #[source] std::io::Error),
    #[error("could not prepare staging directory {0}: {1}")]
    Preparation(PathBuf, #[source] Box<SlotError>),
    #[error(
        "publication from {staged} to {published} returned an error: {source}; the outcome may be uncertain, inspect both paths before recovery"
    )]
    Publication {
        staged: PathBuf,
        published: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("CAS publication ownership: {0:#}")]
    PublicationOwner(#[source] anyhow::Error),
}

pub type Result<T, E = SlotError> = std::result::Result<T, E>;

/// Copy a slot into a new generation directory.
///
/// The tree is copied first while the live SQLite files are skipped, then the
/// database is taken with the SQLite backup API so the copy is a consistent
/// transaction snapshot. The finished directory is published with an
/// exclusive no-replace rename, so an existing generation directory is never
/// overwritten and a failed publication is left for inspection instead of
/// being retried blindly.
pub fn copy_slot(source: &AbSlot, target: &SlotLayout, generation: &RuntimeGeneration) -> Result<AbSlot> {
    prepare_slot_copy(source, target, generation)?.publish()
}

pub(crate) fn copy_slot_under(source: &AbSlot, target: &SlotLayout, generation: &RuntimeGeneration,
    publication: &StorePublication) -> Result<AbSlot> {
    prepare_slot_copy_under(source, target, generation, publication)?.publish()
}

/// Copy the current state into a new incarnation of a retained generation.
/// Only this generated direct child of the installation's versions directory
/// is admitted; the original generation directory remains recovery evidence.
pub(crate) fn copy_rollback_slot_under(source: &AbSlot, target: &SlotLayout,
    generation: &RuntimeGeneration, request: shenko_types::ids::EntityId,
    publication: &StorePublication) -> Result<AbSlot> {
    let slot_dir = target.rollback_slot_dir(generation, request);
    prepare_slot_copy_at_under(source, target, generation, slot_dir, true, publication)?.publish()
}

/// A complete but unadvertised candidate. It owns no installation permit, so
/// filesystem copying and SQLite backup cannot stall live ingress or S1.
/// Its original source selection is checked again at atomic publication.
pub(crate) struct PreparedSlotCopy {
    domain: shenko_types::installation::InstallationDomain,
    source: AbSlot,
    source_binding: CopySourceBinding,
    staged: PathBuf,
    slot: AbSlot,
    // Last: retain the shared CAS owner from before the first physical/SQL
    // exclusion through delayed publication or abandonment of this copy.
    _publication: StorePublication,
}

#[derive(Debug, PartialEq, Eq)]
struct CopySourceBinding {
    ledger_id: String,
    selectors: Vec<String>,
}

pub(crate) fn prepare_slot_copy(source: &AbSlot, target: &SlotLayout,
    generation: &RuntimeGeneration) -> Result<PreparedSlotCopy> {
    let publication = StorePublication::acquire(source.cas_dir.clone())
        .map_err(SlotError::PublicationOwner)?;
    prepare_slot_copy_under(source, target, generation, &publication)
}

fn prepare_slot_copy_under(source: &AbSlot, target: &SlotLayout,
    generation: &RuntimeGeneration, publication: &StorePublication) -> Result<PreparedSlotCopy> {
    let slot_dir = target.slot_dir(generation);
    prepare_slot_copy_at_under(source, target, generation, slot_dir, false, publication)
}

fn prepare_slot_copy_at_under(source: &AbSlot, target: &SlotLayout,
    generation: &RuntimeGeneration, slot_dir: PathBuf, replace_program: bool,
    publication: &StorePublication) -> Result<PreparedSlotCopy> {
    publication.validate_cas(&source.cas_dir).map_err(SlotError::PublicationOwner)?;
    publication.validate_cas(&target.data_dir.join("cas")).map_err(SlotError::PublicationOwner)?;
    let domain = shenko_types::installation::InstallationDomain::open(&target.data_dir)?;
    let slot_name = slot_dir.file_name().ok_or_else(|| SlotError::MissingSlot("candidate slot name missing".into()))?;
    let slot_dir = domain.root().join("versions").join(slot_name);
    let staged = domain.root().join("versions").join(format!(".shenko-stage-{}", uuid::Uuid::new_v4()));
    // Only installation/path admission and creation of an unadvertised staging
    // directory are serialized here. No bulk file or database copy runs here.
    let source_binding = {
        let permit = domain.acquire()?;
        let binding = copy_source_binding(source, domain.root())?;
        if slot_dir.exists() { return Err(SlotError::SlotExists(slot_dir.display().to_string())); }
        let versions = domain.root().join("versions");
        fs::create_dir_all(&versions).map_err(|error| SlotError::Staging(staged.clone(), error))?;
        if fs::symlink_metadata(&versions)?.file_type().is_symlink() || versions.canonicalize()? != versions {
            return Err(SlotError::MissingSlot("generation directory does not belong to the physical installation".into()));
        }
        fs::create_dir(&staged).map_err(|error| SlotError::Staging(staged.clone(), error))?;
        permit.validate(&domain)?;
        binding
    };
    let result = (|| -> Result<()> {
        let source_dir = source.slot_dir.canonicalize()?;
        let db_canon = source.db_path.canonicalize()?;
        let source_artifact = source_dir.join("artifact");
        copy_dir_tree(&source_dir, &staged, &db_canon, domain.root(),
            replace_program.then_some(source_artifact.as_path()))?;
        // SQLite's backup API supplies its own consistent transaction snapshot
        // while the live WAL writer continues. The target is still private.
        backup_database(&source.db_path, &staged.join(SLOT_DB_FILENAME))?;
        let copied_through_seq = crate::migration::watermark_of(&staged.join(SLOT_DB_FILENAME))
            .map_err(|error| SlotError::MissingSlot(format!("backup watermark unreadable: {error}")))?
            .map(|commit| commit.seq.0);
        let copy = Connection::open(staged.join(SLOT_DB_FILENAME))?;
        copy.execute("UPDATE ledger_identity SET ledger_id=?1 WHERE singleton=1",
            [uuid::Uuid::new_v4().to_string()])?;
        copy.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(copy);
        fs::File::open(staged.join(SLOT_DB_FILENAME))?.sync_all()?;
        let manifest = SlotManifest {
            schema_version: SlotManifest::SCHEMA_VERSION, generation: generation.0.clone(),
            cas_dir: domain.root().join("cas").to_string_lossy().into_owned(),
            artifact_path: None, artifact_digest: None, copied_through_seq,
            created_at: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
        };
        // Publish the descriptor INSIDE the private tree before the tree itself
        // is made visible. It is neither a selected slot nor an installed writer.
        durable_replace(&staged, SLOT_MANIFEST_FILENAME, &serde_json::to_vec_pretty(&manifest)?)?;
        fs::File::open(&staged)?.sync_all()?;
        Ok(())
    })();
    result.map_err(|source| SlotError::Preparation(staged.clone(), Box::new(source)))?;
    Ok(PreparedSlotCopy {
        slot: AbSlot {
            generation: generation.clone(), db_path: slot_dir.join(SLOT_DB_FILENAME),
            slot_dir, cas_dir: domain.root().join("cas"), artifact_path: None,
            artifact_digest: None, is_active: false,
        },
        domain, source: source.clone(), source_binding, staged, _publication: publication.clone(),
    })
}

impl PreparedSlotCopy {
    pub(crate) fn publish(self) -> Result<AbSlot> {
        let permit = self.domain.acquire()?;
        let binding = match copy_source_binding(&self.source, self.domain.root()) {
            Err(SlotError::SourceNotSelected(_)) => return Err(SlotError::SourceChanged(self.staged)),
            result => result?,
        };
        if binding != self.source_binding {
            return Err(SlotError::SourceChanged(self.staged));
        }
        permit.validate(&self.domain)?;
        // Never retry or remove either path after an uncertain publication.
        // A competing preparation can publish first; NOREPLACE preserves it.
        rename_no_replace(&self.staged, &self.slot.slot_dir).map_err(|source| SlotError::Publication {
            staged: self.staged.clone(), published: self.slot.slot_dir.clone(), source,
        })?;
        fs::File::open(self.slot.slot_dir.parent().unwrap_or(self.domain.root()))?.sync_all()?;
        Ok(self.slot)
    }
}

fn copy_source_binding(source: &AbSlot, root: &Path) -> Result<CopySourceBinding> {
    let slot = source.slot_dir.canonicalize()?;
    let db = source.db_path.canonicalize()?;
    if (slot != root && slot.parent() != Some(root.join("versions").as_path()))
        || db != slot.join(SLOT_DB_FILENAME) || source.cas_dir.canonicalize()? != root.join("cas") {
        return Err(SlotError::MissingSlot("copy source is outside the same physical installation".into()));
    }
    if source.is_active && resolve_live_slot(root)?.unwrap_or_else(|| root.to_path_buf()) != slot {
        return Err(SlotError::SourceNotSelected(slot));
    }
    let connection = Connection::open_with_flags(&db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    let ledger_id = connection.query_row("SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |row| row.get(0))?;
    let mut statement = connection.prepare("SELECT data FROM activation_selectors ORDER BY agent_id")?;
    let selectors = statement.query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if source.is_active {
        for raw in &selectors {
            let selected: shenko_types::activation::ActivationSelector = serde_json::from_str(raw)?;
            if selected.generation != source.generation {
                return Err(SlotError::SourceNotSelected(slot));
            }
        }
    }
    Ok(CopySourceBinding { ledger_id, selectors })
}

/// Read the descriptor of a slot.
pub fn read_slot_manifest(slot_dir: &Path) -> Result<SlotManifest> {
    let bytes = fs::read(slot_dir.join(SLOT_MANIFEST_FILENAME))?;
    Ok(serde_json::from_slice(&bytes)?)
}

/// Write the descriptor of a slot.
pub fn write_slot_manifest(slot_dir: &Path, manifest: &SlotManifest) -> Result<()> {
    let publication = StorePublication::acquire(PathBuf::from(&manifest.cas_dir))
        .map_err(SlotError::PublicationOwner)?;
    let domain = shenko_types::installation::InstallationDomain::for_store(
        &slot_dir.join(SLOT_DB_FILENAME), Path::new(&manifest.cas_dir))?;
    let permit = domain.as_ref().map(|domain| domain.acquire()).transpose()?;
    write_slot_manifest_under(slot_dir, manifest, &publication, permit.as_ref())
}

pub fn write_slot_manifest_under(slot_dir: &Path, manifest: &SlotManifest,
    publication: &StorePublication,
    permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<()> {
    publication.validate_cas(Path::new(&manifest.cas_dir))
        .map_err(SlotError::PublicationOwner)?;
    if let Some(domain) = shenko_types::installation::InstallationDomain::for_store(
        &slot_dir.join(SLOT_DB_FILENAME), Path::new(&manifest.cas_dir))? {
        permit.ok_or_else(|| std::io::Error::other("slot descriptor requires an installation permit"))?.validate(&domain)?;
    }
    let bytes = serde_json::to_vec_pretty(manifest)?;
    durable_replace(slot_dir, SLOT_MANIFEST_FILENAME, &bytes)?;
    Ok(())
}

/// Resolve and validate the launcher's convenience pointer path. This does
/// not read the activation selector or prove that the slot holds authority;
/// a caller claiming the current selection must also verify the committed
/// selector and its sealed route against this path.
pub fn resolve_live_slot(data_dir: &Path) -> Result<Option<PathBuf>> {
    let pointer = data_dir.join(CURRENT_SLOT_FILENAME);
    let bytes = match fs::read(&pointer) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let value: SlotPointer = serde_json::from_slice(&bytes)?;
    if value.schema_version != 1 { return Err(SlotError::MissingSlot("unsupported launcher pointer schema".into())); }
    let path = validate_slot_path(data_dir, &value.slot_dir)?;
    Ok(Some(path))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotPointer { schema_version: u32, slot_dir: PathBuf }

fn validate_slot_path(data_dir: &Path, slot_dir: &Path) -> Result<PathBuf> {
    let root = data_dir.canonicalize()?;
    let slot = slot_dir.canonicalize()?;
    if slot != root && slot.parent() != Some(root.join("versions").as_path()) {
        return Err(SlotError::MissingSlot("selected slot is outside this installation's declared slot roots".into()));
    }
    if !slot.join(SLOT_DB_FILENAME).is_file() {
        return Err(SlotError::MissingSlot(slot.display().to_string()));
    }
    Ok(slot)
}

fn durable_replace(directory: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let temporary = directory.join(format!(".{name}.stage-{}", uuid::Uuid::new_v4()));
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&temporary)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&temporary, directory.join(name))?;
    fs::File::open(directory)?.sync_all()?;
    Ok(())
}

/// Point the launcher at a slot. This is a convenience pointer, published
/// after the selector CAS; it never carries authority by itself.
pub fn publish_current_slot(data_dir: &Path, slot_dir: &Path) -> Result<()> {
    let publication = StorePublication::acquire(data_dir.join("cas"))
        .map_err(SlotError::PublicationOwner)?;
    let domain = shenko_types::installation::InstallationDomain::open(data_dir)?;
    let permit = domain.acquire()?;
    publish_current_slot_under(data_dir, slot_dir, &publication, &permit)
}

pub fn publish_current_slot_under(data_dir: &Path, slot_dir: &Path,
    publication: &StorePublication,
    permit: &shenko_types::installation::InstallationPermit) -> Result<()> {
    publication.validate_cas(&data_dir.join("cas"))
        .map_err(SlotError::PublicationOwner)?;
    permit.validate(&shenko_types::installation::InstallationDomain::open(data_dir)?)?;
    let pointer = SlotPointer { schema_version: 1, slot_dir: validate_slot_path(data_dir, slot_dir)? };
    durable_replace(data_dir, CURRENT_SLOT_FILENAME, &serde_json::to_vec(&pointer)?)?;
    Ok(())
}

/// Copy the source database with the SQLite backup API into a new file.
pub fn backup_database(src_db: &Path, dst_db: &Path) -> Result<()> {
    let src = Connection::open_with_flags(src_db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    // A source artifact with this name must not be replaced by the backup.
    let new_db = fs::OpenOptions::new().write(true).create_new(true).open(dst_db)?;
    drop(new_db);
    src.backup(DatabaseName::Main, dst_db, None)?;
    Ok(())
}

/// Open a slot's database for reading. Mutation goes through the installed
/// Store/Node boundary; this inspection API cannot expose an unguarded writer.
pub fn open_slot_db(slot: &AbSlot) -> Result<Connection> {
    Ok(Connection::open_with_flags(
        &slot.db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?)
}

fn copy_dir_tree(src: &Path, dst: &Path, skip_db: &Path, installation_root: &Path,
    skip_artifact: Option<&Path>) -> Result<()> {
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let src_path = entry.path();
        // Rollback installs its independently verified retained program into a
        // newly created directory. Never carry a source artifact symlink into
        // that write path; ordinary copied symlinks keep their original rules.
        if skip_artifact == Some(src_path.as_path()) { continue; }
        let name = entry.file_name();
        if src == installation_root && name.to_str().is_some_and(|name| {
            matches!(
                name,
                "versions"
                    | "cas"
                    | "node"
                    | "current-slot"
                    | "update-control.json"
                    | "recovery-programs"
                    | shenko_types::installation::MUTATION_LOCK_FILENAME
            ) || name.starts_with("update-handoff-")
                || name.starts_with(".update-control-")
                || name.starts_with(".current-slot.stage-")
        }) {
            continue;
        }
        if is_sqlite_file(&src_path, skip_db) {
            continue;
        }
        let dst_path = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            let mut builder = fs::DirBuilder::new();
            builder.recursive(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
                // The new owner needs to populate the directory. Never grant
                // group or other access that the source directory denied.
                builder.mode(0o700 | (entry.metadata()?.permissions().mode() & 0o077));
            }
            builder.create(&dst_path)?;
            copy_dir_tree(&src_path, &dst_path, skip_db, installation_root, skip_artifact)?;
        } else if file_type.is_symlink() {
            #[cfg(unix)]
            {
                let target = fs::read_link(&src_path)?;
                std::os::unix::fs::symlink(target, &dst_path)?;
            }
            #[cfg(not(unix))]
            {
                fs::copy(&src_path, &dst_path)?;
            }
        } else {
            fs::copy(&src_path, &dst_path)?;
            fs::File::open(&dst_path)?.sync_all()?;
        }
    }
    fs::File::open(dst)?.sync_all()?;
    Ok(())
}

fn is_sqlite_file(path: &Path, db_path: &Path) -> bool {
    if path == db_path {
        return true;
    }
    ["-wal", "-shm", "-journal"]
        .iter()
        .any(|suffix| path == sidecar_path(db_path, suffix))
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// A filesystem-safe name for a generation.
pub fn sanitize_generation(generation: &RuntimeGeneration) -> String {
    let sanitized: String = generation
        .0
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{}-{}", sanitized.trim_matches('.').chars().take(48).collect::<String>(),
        Digest::blake3(generation.0.as_bytes()).to_string().replace(':', "-"))
}

/// Publish a retained executable atomically without leaving a partial target
/// on crash. If the target already exists, callers still verify its bytes.
pub(crate) fn retain_file_no_replace(
    directory: &Path,
    name: &str,
    bytes: &[u8],
    permissions: Option<fs::Permissions>,
) -> Result<PathBuf> {
    use std::io::Write;
    let target = directory.join(name);
    if target.exists() {
        return Ok(target);
    }
    let staged = directory.join(format!(".{name}.stage-{}", uuid::Uuid::new_v4()));
    let write_result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&staged)?;
        file.write_all(bytes)?;
        if let Some(permissions) = permissions {
            file.set_permissions(permissions)?;
        }
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&staged);
        return Err(error.into());
    }
    match rename_no_replace(&staged, &target) {
        Ok(()) => {
            fs::File::open(directory)?.sync_all()?;
            Ok(target)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(&staged);
            Ok(target)
        }
        Err(error) => {
            let _ = fs::remove_file(&staged);
            Err(error.into())
        }
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "visionos",
    target_os = "watchos"
))]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(Into::into)
}

#[cfg(windows)]
fn rename_no_replace(from: &Path, to: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileW;

    let mut from: Vec<u16> = from.as_os_str().encode_wide().collect();
    let mut to: Vec<u16> = to.as_os_str().encode_wide().collect();
    if from.contains(&0) || to.contains(&0) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains NUL",
        ));
    }
    from.push(0);
    to.push(0);
    // SAFETY: both pointers refer to NUL-terminated strings alive for this
    // call; MoveFileW does not replace an existing destination.
    if unsafe { MoveFileW(from.as_ptr(), to.as_ptr()) } == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "android",
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "visionos",
    target_os = "watchos"
)))]
fn rename_no_replace(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "exclusive directory publication is not supported on this platform",
    ))
}
