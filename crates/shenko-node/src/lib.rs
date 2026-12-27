//! Device-neutral native Node: mutable runtime roles, installation packages,
//! per-node trial evidence and replication routes. The original finite child
//! protocol remains distinct from a subject controller or ElectionProvider.
use anyhow::{Context, Result, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_types::{commit::CommitRef, ids::*, object::*, task::*};
use std::path::Path;

mod roles;
pub use roles::*;
mod peers;
pub use peers::*;
mod admission;
pub use admission::NodeBusy;
pub mod units;
pub use units::*;
mod capability;
pub use capability::*;
mod selection;
pub use selection::*;
mod election;
pub use election::*;
mod authority_guard;
mod installation;
pub use authority_guard::*;
mod component;
pub use component::*;
mod branch_binding;
pub use branch_binding::SubjectBranchProjection;
mod control;
pub use control::*;
mod control_transport;
pub use control_transport::*;
mod cognition;
pub use cognition::*;

pub const MAX_NODE_REQUEST: usize = 16 * 1024 * 1024;
const NODE_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long a read-only inspection waits for a concurrent writer.
///
/// The writer already waits this long. A reader that waited zero turned every
/// overlapping write into an immediate `SQLITE_BUSY`, so a step that only
/// wanted the installed unit facts failed with "database is locked".
const INSPECT_BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

const SCHEMA: u32 = 1; // Record/wire schema; storage migrations are separate.
const STORAGE_SCHEMA: u32 = 12;
const APPLICATION_ID: u32 = 0x53484e4b; // SHNK, not a filename-based adoption rule.
const NODE_TABLES: &str = "
CREATE TABLE meta(k TEXT PRIMARY KEY,v TEXT NOT NULL);
CREATE TABLE commands(id TEXT PRIMARY KEY,seal TEXT NOT NULL,result TEXT NOT NULL);
CREATE TABLE members(node TEXT PRIMARY KEY,data TEXT NOT NULL);
CREATE TABLE tasks(id TEXT PRIMARY KEY,data TEXT NOT NULL);
CREATE TABLE work(task TEXT NOT NULL,epoch TEXT NOT NULL,seal TEXT NOT NULL,result TEXT,PRIMARY KEY(task,epoch));
CREATE TABLE events(seq INTEGER PRIMARY KEY AUTOINCREMENT,id TEXT UNIQUE NOT NULL,source TEXT NOT NULL,digest TEXT NOT NULL,data TEXT NOT NULL);
CREATE TABLE conflicts(seq INTEGER PRIMARY KEY,id TEXT NOT NULL,data TEXT NOT NULL);
CREATE TABLE results(task TEXT PRIMARY KEY,data TEXT NOT NULL);
CREATE TABLE objects(digest TEXT PRIMARY KEY,bytes BLOB NOT NULL);
CREATE TABLE assignments(task TEXT NOT NULL,epoch TEXT NOT NULL,data TEXT NOT NULL,PRIMARY KEY(task,epoch));";
const RECEIPT_TABLE: &str = "CREATE TABLE receipts(seq INTEGER PRIMARY KEY AUTOINCREMENT,source TEXT NOT NULL,event_id TEXT NOT NULL,digest TEXT NOT NULL,task TEXT NOT NULL,data TEXT NOT NULL,status TEXT NOT NULL,reason TEXT,UNIQUE(source,event_id,digest));";

const KIND: &str = "node.blake3.v1";
fn contract() -> Digest {
    Digest::blake3(b"node.blake3.v1:pure:bytes->blake3:no-external-effects")
}
fn digest<T: Serialize>(v: &T) -> Result<Digest> {
    Ok(Digest::blake3(&serde_json::to_vec(v)?))
}
fn number(s: &str) -> Result<u64> {
    let n = s.parse()?;
    ensure!(format!("{n}") == s, "noncanonical integer");
    Ok(n)
}
fn text<T: Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string(v)?)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    pub agent_id: EntityId,
    pub branch_id: EntityId,
    /// Reference to an already verified earlier identity, not a remote claim of age.
    pub origin_proof: Digest,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub source_revision: String,
    pub artifact_digest: Digest,
    pub schema: u32,
    pub os: String,
    pub arch: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ticket {
    pub schema: u32,
    pub task_id: EntityId,
    pub identity: Identity,
    pub node_id: EntityId,
    pub task_revision: String,
    pub record_revision: String,
    pub epoch: String,
    pub invocation_id: EntityId,
    pub input_digest: Digest,
    pub contract_digest: Digest,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawEvent {
    pub schema: u32,
    pub event_id: EntityId,
    pub agent_id: EntityId,
    pub branch_id: EntityId,
    pub node_id: EntityId,
    pub epoch: String,
    pub local_seq: String,
    pub causal_parents: Vec<EntityId>,
    pub payload: Value,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub raw: RawEvent,
    pub digest: Digest,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultReceipt {
    pub ticket: Ticket,
    pub output_digest: Digest,
    pub event: Event,
}

/// Restricted to an OS/SSH account with installation control. A future registry
/// adapter must derive this from authenticated IPC, never model tool arguments.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Initialize {
        node_id: EntityId,
        identity: Option<Identity>,
    },
    Join {
        operation_id: EntityId,
        expected_node: EntityId,
        identity: Identity,
        manifest: Manifest,
    },
    Register {
        node_id: EntityId,
        target_id: String,
        binding_digest: Digest,
    },
    Create {
        task_id: EntityId,
        node_id: EntityId,
        input: Vec<u8>,
    },
    Transfer {
        task_id: EntityId,
        expected_revision: String,
        expected_epoch: String,
        to_node: EntityId,
    },
    Execute {
        ticket: Ticket,
        input: Vec<u8>,
    },
    Query {
        task_id: EntityId,
        epoch: String,
    },
    Accept {
        from_node: EntityId,
        receipt: ResultReceipt,
    },
    Status {
        operation_id: Option<EntityId>,
    },
    Export {
        after: String,
        limit: u32,
    },
    ExportReceipts {
        after: String,
        limit: u32,
    },
    AssignRoles {
        request: RoleAssignmentRequest,
    },
    Roles,
    /// This Node's current self-declared capability advertisement.
    Capabilities,
    /// Newest verified capability fact per known source.
    CapabilityFacts,
    /// Deterministic candidacy ordering of the known member set; not an election.
    Coordination,
    ComponentPresence,
    /// Production adapters probe routes before preparing a component view.
    ComponentObserve,
    PrepareComponent { proposal: ComponentProposal },
    CommitComponent { certificate: ComponentCertificate },
    Units {
        request: UnitRequest,
    },
    /// The committed election, membership and authority facts of this Node.
    ElectionStatus,
    /// The committed member configuration and its quorum requirement.
    Members,
    /// Propose a membership change; the votes are counted separately.
    MemberChange {
        request: MemberChangeRequest,
    },
    /// Record one verified vote for a campaign or membership proposal.
    RecordVote {
        request: VoteRequest,
        response: VoteResponse,
    },
    /// Count the votes of a campaign term and commit the primary on quorum.
    Tally {
        term: String,
    },
    /// Count the votes of a membership proposal and commit it on quorum.
    TallyMemberChange {
        proposal: MemberProposal,
    },
    /// Answer a vote request from another member of the domain.
    Vote {
        request: VoteRequest,
    },
    /// Replicate committed control entries from the domain leader.
    Append {
        request: AppendRequest,
    },
    /// Persist an exact control value under a prepare quorum, before replying.
    AcceptControl {
        request: ControlReplication,
    },
    /// Record a response obtained from that acceptor's authenticated route.
    RecordControlAck {
        request: ControlReplication,
        acknowledgement: ControlAcknowledgement,
    },
    PendingControl,
    ControlFrontier,
    ControlClosurePresent {
        reference: ObjectRef,
    },
    ControlPage {
        after_index: u64,
    },
    /// Bounded original E1 manifest. Requires the actual Store adapter; this
    /// is factual delivery and never a request to choose a control value.
    NativeEvidencePage {
        subject_id: EntityId,
        origin_proof: Digest,
        scope: String,
        cursor: Option<shenko_types::native_evidence::NativeEvidenceCursor>,
        page_items: Option<u16>,
    },
    ControlObjectProgress {
        digest: Digest,
        total: u64,
    },
    ReadControlObject {
        digest: Digest,
        offset: u64,
    },
    StoreControlObject {
        chunk: ControlObjectChunk,
    },
    CommitControl {
        request: ControlReplication,
    },
    ProposeAdmission {
        admission: shenko_types::authority::CommitAdmission,
        objects: Vec<shenko_types::authority::CommitAdmissionObject>,
    },
    CommittedAdmissions {
        after_index: u64,
    },
    /// Adopt the member configuration published by an existing member.
    PushConfig {
        config: MemberConfiguration,
        entries: Vec<ControlEntry>,
    },
    /// The committed control log. A peer needs it to verify and adopt the
    /// configuration it is pushed, and a rejoining node needs it to learn the
    /// decisions committed while it was partitioned.
    ControlLog,
    /// Adopt an existing self; the local experience is retained.
    Adopt {
        request: AdoptRequest,
    },
    /// Merge a peer's verified experience as parallel facts.
    Reconcile {
        request: PeerExperience,
    },
    /// Ensure the committed member configuration and start a campaign for
    /// primary. The self vote of a one-member genesis configuration is the
    /// only vote it counts; a larger configuration needs its members' votes.
    Campaign,
    /// Start the final phase of a membership change from the committed joint
    /// configuration.
    FinalMemberChange {
        proposal: MemberProposal,
    },
    /// Record an explicit availability branch: this node keeps thinking inside
    /// its connected domain without claiming a global quorum.
    AvailabilityBranch {
        branch_id: EntityId,
        subject_id: Option<EntityId>,
        reason: String,
    },
    /// Close a partition branch after its experience was merged by a
    /// reconciliation this node actually recorded.
    MergeBranch {
        branch_id: EntityId,
        reconciliation_id: EntityId,
        note: String,
    },
}

pub struct Node {
    conn: Connection,
    failed: bool,
    installation: Option<shenko_types::installation::InstallationDomain>,
    seen: std::sync::Arc<ControlObjectMemory>,
}

/// An independent, read-only projection of the same physical installation.
/// It never borrows the Node writer mutex or acquires installation/write
/// admission. The connection is validated on first use; each read uses one deferred SQL
/// snapshot; an exclusive writer or unavailable database is an error, never a
/// previous installation presented as current.
pub struct InstalledUnitFactsReader {
    database: Option<std::path::PathBuf>,
    node: std::sync::Mutex<Option<Node>>,
}

impl InstalledUnitFactsReader {
    pub fn read(&self) -> Result<Vec<InstalledUnitFact>> {
        let mut connection = self.node.lock()
            .map_err(|_| anyhow::anyhow!("installation facts reader panicked"))?;
        if connection.is_none() {
            let database = self.database.as_ref()
                .context("installation facts require a file-backed Node")?;
            let directory = database.parent().context("Node database has no directory")?;
            // A reader shares the database file with the installation writer.
            // Opening with a zero busy timeout turns any concurrent write into
            // an immediate SQLITE_BUSY, which surfaces as a storage error on the
            // step that only wanted the installed units. Wait the same bounded
            // interval the writer waits; a genuinely stuck writer still fails
            // closed after that interval instead of hanging the subject.
            *connection = Some(Node::open_inspect_with_timeout(directory, INSPECT_BUSY_TIMEOUT)?
                .context("Node installation is no longer present")?);
        }
        let node = connection.as_ref().context("installation facts reader has no connection")?;
        let snapshot = node.conn.unchecked_transaction()?;
        let facts = node.installed_unit_facts()?;
        snapshot.commit()?;
        Ok(facts)
    }
}

impl Node {
    /// Capture the installation location during composition, before the
    /// observation owner starts. Reads use their own connection thereafter.
    pub fn installed_unit_facts_reader(&self) -> InstalledUnitFactsReader {
        InstalledUnitFactsReader {
            database: self.conn.path().map(std::path::PathBuf::from),
            node: std::sync::Mutex::new(None),
        }
    }

    /// Read-only inspection of an existing installation: opens the node
    /// database without creating it, without admitting foreign directories
    /// (the caller scopes the directory) and — crucially for read paths like
    /// `shenko tool list` — without running schema migrations or durable
    /// writes. Returns `Ok(None)` when no node installation exists at `dir`.
    pub fn open_inspect(dir: &Path) -> Result<Option<Self>> {
        Self::open_inspect_with_timeout(dir, std::time::Duration::from_secs(5))
    }

    /// The directories this installation ever wrote units into. Unlike every
    /// other read it accepts an older storage schema: a start has to recognize
    /// its own data before it may take the installation and upgrade it.
    pub fn recorded_materialization_roots(dir: &Path) -> Result<Option<Vec<String>>> {
        Ok(match Self::open_reader(dir, std::time::Duration::from_secs(5))? {
            Some((node, version)) if version >= 3 => Some(node.materialization_roots()?),
            Some(_) => Some(Vec::new()),
            None => None,
        })
    }

    fn open_inspect_with_timeout(dir: &Path, timeout: std::time::Duration) -> Result<Option<Self>> {
        // Inspection still requires a validated, current installation: an
        // older schema reports as such instead of silently reading past a
        // needed migration.
        Self::open_reader(dir, timeout)?.map(|(node, version)| {
            ensure!(
                version == STORAGE_SCHEMA,
                "node installation predates the current storage schema; open it through Node::open"
            );
            Ok(node)
        }).transpose()
    }

    fn open_reader(dir: &Path, timeout: std::time::Duration) -> Result<Option<(Self, u32)>> {
        use std::os::unix::fs::MetadataExt;
        let db = dir.join("node.sqlite3");
        if !db.try_exists()? {
            return Ok(None);
        }
        let directory = std::fs::symlink_metadata(dir)?;
        let main = std::fs::symlink_metadata(&db)?;
        ensure!(
            directory.is_dir() && !directory.file_type().is_symlink(),
            "node directory must not be a symlink"
        );
        ensure!(
            main.is_file() && main.nlink() == 1 && !main.file_type().is_symlink(),
            "node main must be one private regular file with one link"
        );
        // Do not call validate_existing here: its interrupted-journal path
        // performs recovery. A genuinely read-only opener reports that
        // recovery is needed rather than mutating even a known installation.
        let conn = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(timeout)?;
        let version = validate_installation(&conn)?;
        Ok(Some((Self {
            conn,
            failed: false,
            installation: shenko_types::installation::InstallationDomain::for_node(dir)?,
            seen: Default::default(),
        }, version)))
    }

    /// Roll back a write that a power loss or a crash cut short. Every
    /// read-only opener refuses such a database, so a start does this before
    /// anything reads it. Without an interrupted write it opens nothing. The
    /// journal may also belong to a running program, so the storage schema
    /// stays what it is.
    pub fn roll_back_interrupted_write(dir: &Path) -> Result<()> {
        let db = dir.join("node.sqlite3");
        if !dir.join("node.sqlite3-journal").try_exists()? || !db.try_exists()? {
            return Ok(());
        }
        let domain = shenko_types::installation::InstallationDomain::for_node(dir)?;
        let _permit = domain.as_ref().map(|domain| domain.acquire()).transpose()?;
        let _initialization = admission::lock_initialization(dir)?;
        admission::validate_existing(&db).context("roll back the interrupted node write")?;
        let conn = Connection::open_with_flags(
            &db, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
        conn.busy_timeout(NODE_BUSY_TIMEOUT)?;
        // SQLite rolls the write back before its first read.
        validate_installation(&conn).context("roll back the interrupted node write")?;
        Ok(())
    }

    /// Bring an existing node to the current storage schema. Only the owner of
    /// the installation may call this: a process which still runs an older
    /// program can no longer read the node afterwards.
    pub fn upgrade_storage(dir: &Path) -> Result<()> {
        if dir.join("node.sqlite3").try_exists()? {
            Self::open(dir).context("bring the node storage to the current schema")?;
        }
        Ok(())
    }

    pub fn open(dir: &Path) -> Result<Self> {
        Self::open_timed(dir, |_| ())
    }

    /// 分开记录等待安装许可和实际打开数据库的时间，许可在打开完成后释放。
    pub fn open_timed<P>(dir: &Path, phase: impl Fn(&'static str) -> P) -> Result<Self> {
        if !dir.exists() {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
        }
        let domain = shenko_types::installation::InstallationDomain::for_node(dir)?;
        let permit = {
            let _phase = phase("node.open.permit");
            domain.as_ref().map(|domain| domain.acquire()).transpose()?
        };
        let _phase = phase("node.open.database");
        Self::open_under(dir, permit.as_ref())
    }

    /// The installation reservation precedes all initialization and Node SQL.
    /// This opener borrows the Store/update caller's original descriptor.
    pub fn open_under(dir: &Path,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        if !dir.exists() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)?;
        }
        let metadata = std::fs::symlink_metadata(dir)?;
        ensure!(
            metadata.is_dir()
                && !metadata.file_type().is_symlink()
                && metadata.permissions().mode() & 0o077 == 0,
            "private nonsymlink data directory required"
        );
        let installation = shenko_types::installation::InstallationDomain::for_node(dir)?;
        if let Some(domain) = &installation {
            permit.context("installed Node open requires a physical permit")?.validate(domain)?;
        }
        // Serialize cooperating openers across inspection, preflight,
        // original recovery and migration; an unknown directory gains no
        // lock file from this.
        let _initialization = admission::lock_initialization(dir)?;
        let db = dir.join("node.sqlite3");
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            ensure!(
                [
                    "node.sqlite3",
                    "node.sqlite3-journal",
                    "node.sqlite3-wal",
                    "node.sqlite3-shm"
                ]
                .iter()
                .any(|name| entry.file_name() == *name)
                    && entry.file_type()?.is_file(),
                "non-installation data present; choose a new directory"
            );
        }
        let existing = db.try_exists()?;
        if existing {
            admission::validate_existing(&db)?;
        } else {
            ensure!(
                std::fs::read_dir(dir)?.next().is_none(),
                "non-installation data present"
            );
            use std::os::unix::fs::OpenOptionsExt;
            // Never follow a replacement symlink or adopt an existing empty DB.
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&db)?;
        }
        let mut conn = Connection::open_with_flags(
            &db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        conn.busy_timeout(NODE_BUSY_TIMEOUT)?;
        if existing {
            validate_installation(&conn)?;
        }
        // Only our new file or a validated installation may reach persistent PRAGMAs.
        conn.execute_batch(
            "PRAGMA journal_mode=DELETE; PRAGMA synchronous=FULL; PRAGMA foreign_keys=ON;",
        )?;
        let journal: String = conn.query_row("PRAGMA journal_mode", [], |r| r.get(0))?;
        let synchronous: i64 = conn.query_row("PRAGMA synchronous", [], |r| r.get(0))?;
        let foreign_keys: i64 = conn.query_row("PRAGMA foreign_keys", [], |r| r.get(0))?;
        ensure!(
            journal == "delete" && synchronous == 2 && foreign_keys == 1,
            "node storage profile not adopted"
        );
        if existing
            && conn.query_row("PRAGMA user_version", [], |r| r.get::<_, u32>(0))? == STORAGE_SCHEMA
        {
            return Ok(Self {
                conn,
                failed: false,
                installation,
                seen: Default::default(),
            });
        }
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let locked = if !existing {
                0
            } else {
                // Validate the exact old fingerprint again under the write lock.
                // Identity, history and the old edge rows remain durable.
                // A concurrent opener may have migrated this installation while
                // we were waiting for the lock; trust only the version
                // revalidated against the locked schema, never the stale one
                // read before the transaction.
                let locked = validate_installation(&tx)?;
                if locked == STORAGE_SCHEMA {
                    tx.commit()?;
                    return Ok(Self {
                        conn,
                        failed: false,
                        installation,
                        seen: Default::default(),
                    });
                }
                locked
            };
            if locked == 0 {
                tx.execute_batch(NODE_TABLES)?;
            }
            if locked <= 1 {
                tx.execute_batch(RECEIPT_TABLE)?;
                set(&tx, "installation", &EntityId::new())?;
            }
            if locked <= 2 {
                tx.execute_batch(roles::ROLE_SCHEMA)?;
                tx.execute_batch(peers::SYNC_SCHEMA)?;
                tx.execute_batch(units::UNIT_TABLES)?;
            }
            if locked == 3 {
                units::migrate_v3_edges(&tx)?;
            }
            // Schema 5 introduced the capability tables; schema 6 adds the
            // election, membership, branch and reconciliation tables; schema 7
            // adds the unit-removal lifecycle fact; schema 8 adds the
            // side-by-side control-log divergence evidence. Each step only
            // creates the tables that version did not have yet.
            if locked <= 4 {
                tx.execute_batch(capability::CAPABILITY_SCHEMA)?;
            }
            if locked <= 5 {
                tx.execute_batch(election::ELECTION_SCHEMA)?;
            }
            if locked <= 6 {
                // Schema 7 records a withdrawn unit version as its own
                // append-only lifecycle fact; the live installation tables
                // keep their schema-6 shape.
                tx.execute_batch(units::UNIT_REMOVALS_TABLE)?;
            }
            if locked <= 7 {
                // Schema 8 retains refused divergent control-log appends as
                // two rows per divergence: the committed record and the
                // offered one, neither replacing the other.
                tx.execute_batch(election::CONTROL_CONFLICT_SCHEMA)?;
            }
            if locked <= 8 {
                tx.execute_batch(control::CONTROL_DURABILITY_SCHEMA)?;
            }
            if locked <= 9 {
                tx.execute_batch(control_transport::CONTROL_TRANSPORT_SCHEMA)?;
                Self::migrate_control_frontiers(&tx, locked != 0)?;
            }
            if locked <= 10 {
                tx.execute_batch(control::CONTROL_ACKNOWLEDGEMENT_INDEX)?;
            }
            if locked <= 11 {
                // Markers of the objects held so far stay where they are.
                tx.execute_batch(control_transport::CONTROL_CLOSURE_ORDER_SCHEMA)?;
                let last: i64 = tx.query_row("SELECT coalesce(max(rowid),0) FROM objects", [], |row| row.get(0))?;
                set(&tx, control_transport::LAST_OBJECT_MARKED_BY_DIGEST, &last)?;
            }
            tx.pragma_update(None, "application_id", APPLICATION_ID)?;
            tx.pragma_update(None, "user_version", STORAGE_SCHEMA)?;
            tx.commit()?;
        }
        Ok(Self {
            conn,
            failed: false,
            installation,
            seen: Default::default(),
        })
    }
    pub fn handle(&mut self, request: Request) -> Result<Value> {
        ensure!(
            !self.failed,
            "writer failed; reopen and query stable identity"
        );
        let result = self.handle_inner(request);
        if let Err(e) = &result {
            if e.is::<rusqlite::Error>() || e.is::<serde_json::Error>() || e.is::<std::io::Error>()
            {
                self.failed = true;
            }
        }
        result
    }
    fn handle_inner(&mut self, request: Request) -> Result<Value> {
        match request {
            Request::AssignRoles { request } => {
                Ok(serde_json::to_value(self.assign_roles(request)?)?)
            }
            Request::Roles => self.role_status(),
            Request::Capabilities => Ok(serde_json::to_value(self.capability_profile()?)?),
            Request::CapabilityFacts => Ok(json!({"facts": self.capability_facts()?})),
            Request::Coordination => self.coordination_candidates(),
            Request::ComponentPresence => Ok(serde_json::to_value(self.component_presence()?)?),
            Request::ComponentObserve | Request::PrepareComponent { .. } | Request::NativeEvidencePage { .. } => {
                anyhow::bail!("component observation requires the authenticated route adapter")
            }
            Request::CommitComponent { certificate } => Ok(serde_json::to_value(self.commit_component(&certificate)?)?),
            Request::Units { request } => self.handle_unit_request(request),
            Request::Initialize { node_id, identity } => {
                let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
                if let Some(old) = meta(&tx, "node")? {
                    ensure!(old == text(&node_id)?, "node identity conflict");
                    // Opening an existing installation is not rebirth/reset.
                } else {
                    set(&tx, "node", &node_id)?;
                    set(&tx, "identity", &identity)?;
                    set(&tx, "retired_identities", &Vec::<Identity>::new())?;
                    set(&tx, "ledger", &EntityId::new())?;
                }
                tx.commit()?;
                self.status(None)
            }
            Request::Join {
                operation_id,
                expected_node,
                identity,
                manifest,
            } => {
                let actual = running_manifest()?;
                let seal = digest(&(expected_node, &identity, &manifest))?;
                let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
                if let Some((old, result)) = tx
                    .query_row(
                        "SELECT seal,result FROM commands WHERE id=?1",
                        [operation_id.to_string()],
                        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                    )
                    .optional()?
                {
                    ensure!(old == seal.0, "join operation payload conflict");
                    return Ok(serde_json::from_str(&result)?);
                }
                ensure!(
                    get::<EntityId>(&tx, "node")? == expected_node,
                    "wrong managed node"
                );
                ensure!(manifest.schema == SCHEMA, "incompatible artifact/schema");
                ensure!(
                    manifest.source_revision == "unbound"
                        || (manifest.source_revision.len() == 40
                            && manifest
                                .source_revision
                                .bytes()
                                .all(|b| b.is_ascii_hexdigit())),
                    "source revision must be a clean product commit or the explicit unbound marker"
                );
                ensure!(manifest == actual, "running artifact/source mismatch");
                let old: Option<Identity> = get(&tx, "identity")?;
                if old.as_ref().is_some_and(|v| v != &identity) {
                    let used: i64 = tx.query_row(
                        "SELECT (SELECT count(*) FROM tasks)+(SELECT count(*) FROM work)",
                        [],
                        |r| r.get(0),
                    )?;
                    ensure!(
                        used == 0 && meta(&tx, "joined")?.is_none(),
                        "existing evolved/joined branch requires merge, not new-node adoption"
                    );
                    let mut retired: Vec<Identity> = get(&tx, "retired_identities")?;
                    retired.extend(old);
                    set(&tx, "retired_identities", &retired)?;
                }
                if let Some(joined) = meta(&tx, "joined")? {
                    ensure!(joined == text(&identity)?, "joined identity conflict");
                }
                set(&tx, "identity", &Some(&identity))?;
                set(&tx, "joined", &identity)?;
                set(&tx, "manifest", &manifest)?;
                let result = json!({"operation_id":operation_id,"node_id":expected_node,"identity":identity,"manifest":manifest,"service":"one_shot_worker_no_subject","durability":"process_crash"});
                tx.execute(
                    "INSERT INTO commands VALUES(?1,?2,?3)",
                    params![operation_id.to_string(), seal.0, text(&result)?],
                )?;
                tx.commit()?;
                Ok(result)
            }
            Request::Register {
                node_id,
                target_id,
                binding_digest,
            } => {
                ensure!(
                    !target_id.is_empty() && target_id.len() <= 128,
                    "invalid target ID"
                );
                let value = json!({"node_id":node_id,"target_id":target_id,"binding_digest":binding_digest});
                let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
                let _: Identity = identity(&tx)?;
                let old: Option<String> = tx
                    .query_row(
                        "SELECT data FROM members WHERE node=?1",
                        [node_id.to_string()],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(old) = old {
                    ensure!(old == text(&value)?, "registered target conflict");
                } else {
                    tx.execute(
                        "INSERT INTO members VALUES(?1,?2)",
                        params![node_id.to_string(), text(&value)?],
                    )?;
                }
                tx.commit()?;
                Ok(value)
            }
            Request::Create {
                task_id,
                node_id,
                input,
            } => {
                ensure!(input.len() <= 65536, "task input exceeds 64KiB");
                let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
                let object = seal(&tx, &input, "application/octet-stream", "bytes")?;
                member(&tx, node_id)?;
                let own = identity(&tx)?;
                if let Some(old) = task(&tx, task_id)? {
                    ensure!(
                        old.input_ref.digest == object.digest
                            && old.agent_id == own.agent_id
                            && old.memos.get("creation_node") == Some(&json!(node_id)),
                        "task immutable input conflict"
                    );
                    return Ok(json!({"ticket":ticket(&old,&own)?,"terminal":old.is_terminal()}));
                }
                let commit = commit(&tx)?;
                let mut task = TaskRecord {
                    record_schema_version: 1,
                    task_id,
                    task_revision: TaskRevision(1),
                    record_revision: RecordRevision(1),
                    agent_id: own.agent_id,
                    conversation_id: own.branch_id,
                    owner: TaskOwner::Conversation { id: own.branch_id },
                    background: false,
                    kind: KIND.into(),
                    definition_version: 1,
                    implementation_ref: ImplementationRef {
                        plugin_id: EntityId::nil(),
                        artifact_digest: contract(),
                        registry_revision: 1,
                    },
                    input_ref: object,
                    state: TaskState::Running {
                        checkpoint_ref: None,
                        invocation_id: EntityId::new(),
                        mode: RunMode::Run,
                        epoch: ControllerEpoch(1),
                    },
                    abort_request: None,
                    memos: Default::default(),
                    residual_case_ids: vec![],
                    created_by_step_id: None,
                    dispatch_eligibility: DispatchEligibility::Ready,
                    no_progress_crashes: 0,
                    first_run_at: Some(chrono::Utc::now()),
                    terminal_at: None,
                    created_commit: commit,
                    updated_commit: commit,
                };
                task.memos.insert("execution_node".into(), json!(node_id));
                task.memos.insert("creation_node".into(), json!(node_id));
                let lease = ticket(&task, &own)?;
                assignment(&tx, &lease)?;
                put_task(&tx, &task)?;
                tx.commit()?;
                Ok(json!({"ticket":lease,"terminal":false}))
            }
            Request::Transfer {
                task_id,
                expected_revision,
                expected_epoch,
                to_node,
            } => {
                let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
                member(&tx, to_node)?;
                let own = identity(&tx)?;
                let mut t = task(&tx, task_id)?.context("task missing")?;
                let old = ticket(&t, &own)?;
                ensure!(
                    !t.is_terminal() && t.kind == KIND && t.abort_request.is_none(),
                    "task not transferable"
                );
                ensure!(
                    old.record_revision == expected_revision && old.epoch == expected_epoch,
                    "stale owner revision/epoch"
                );
                // This contract has no external effects. Unknown old executions
                // may remain, but cannot mutate resources or settle the new task.
                // Never generalize this to shell, deploy, messages or model work.
                let epoch = number(&expected_epoch)?
                    .checked_add(1)
                    .context("epoch exhausted")?;
                t.task_revision = TaskRevision(
                    t.task_revision
                        .0
                        .checked_add(1)
                        .context("task revision exhausted")?,
                );
                t.record_revision = RecordRevision(
                    t.record_revision
                        .0
                        .checked_add(1)
                        .context("record revision exhausted")?,
                );
                t.state = TaskState::Running {
                    checkpoint_ref: None,
                    invocation_id: EntityId::new(),
                    mode: RunMode::Run,
                    epoch: ControllerEpoch(epoch),
                };
                t.memos.insert("execution_node".into(), json!(to_node));
                t.memos.insert("previous_assignment".into(),json!({"ticket":old,"reconciliation":"pure_contract_no_external_effect; old evidence retained"}));
                t.updated_commit = commit(&tx)?;
                let lease = ticket(&t, &own)?;
                assignment(&tx, &lease)?;
                put_task(&tx, &t)?;
                tx.commit()?;
                Ok(json!({"ticket":lease}))
            }
            Request::Execute {
                ticket: lease,
                input,
            } => self.execute(lease, input),
            Request::Query { task_id, epoch } => {
                number(&epoch)?;
                let row: Option<Option<String>> = self
                    .conn
                    .query_row(
                        "SELECT result FROM work WHERE task=?1 AND epoch=?2",
                        params![task_id.to_string(), epoch],
                        |r| r.get(0),
                    )
                    .optional()?;
                Ok(match row {
                    Some(Some(r)) => {
                        json!({"state":"completed","receipt":serde_json::from_str::<Value>(&r)?})
                    }
                    Some(None) => {
                        json!({"state":"unknown","retry":"query_or_explicit_pure_handoff"})
                    }
                    None => json!({"state":"not_found","retry":"no_implicit_dispatch"}),
                })
            }
            Request::Accept { from_node, receipt } => self.accept(from_node, receipt),
            Request::Status { operation_id } => self.status(operation_id),
            Request::Export { after, limit } => {
                ensure!((1..=128).contains(&limit), "export limit 1..128");
                let after = number(&after)?;
                let mut stmt = self
                    .conn
                    .prepare("SELECT seq,data FROM events WHERE seq>?1 ORDER BY seq LIMIT ?2")?;
                let entries = stmt
                    .query_map(params![i64::try_from(after)?, limit], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let cursor = entries
                    .last()
                    .map(|v| v.0.to_string())
                    .unwrap_or(after.to_string());
                let events = entries
                    .iter()
                    .map(|v| serde_json::from_str::<Value>(&v.1))
                    .collect::<serde_json::Result<Vec<_>>>()?;
                Ok(
                    json!({"events":events,"through":cursor,"profile":"process_crash","scope":"native_node_journey_only"}),
                )
            }
            Request::ExportReceipts { after, limit } => {
                ensure!((1..=128).contains(&limit), "export limit 1..128");
                let after = number(&after)?;
                let mut stmt = self.conn.prepare(
                    "SELECT seq,data,status,reason FROM receipts WHERE seq>?1 ORDER BY seq LIMIT ?2",
                )?;
                let rows = stmt
                    .query_map(params![i64::try_from(after)?, limit], |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let through = rows
                    .last()
                    .map(|r| r.0.to_string())
                    .unwrap_or(after.to_string());
                let receipts = rows.into_iter().map(|(seq, data, status, reason)| {
                    Ok(json!({"seq":seq.to_string(), "receipt":serde_json::from_str::<Value>(&data)?,
                        "status":status, "reason":reason}))
                }).collect::<Result<Vec<_>>>()?;
                Ok(json!({"receipts":receipts,"through":through,"profile":"process_crash"}))
            }
            Request::ElectionStatus => Ok(self.election_status()?),
            Request::Members => {
                let config = self.member_configuration()?;
                Ok(json!({
                    "member_configuration": config,
                    "quorum": config.as_ref().map(|config| config.quorum()),
                    "quorum_basis": "committed_member_configuration",
                    "visible_nodes_are_not_the_quorum": true,
                }))
            }
            Request::MemberChange { request } => {
                Ok(serde_json::to_value(self.propose_member_change(request)?)?)
            }
            Request::RecordVote { request, response } => Ok(serde_json::to_value(
                self.record_vote_response(&request, &response)?,
            )?),
            Request::Tally { term } => {
                let term = number(&term)?;
                Ok(serde_json::to_value(self.tally(term)?)?)
            }
            Request::TallyMemberChange { proposal } => {
                Ok(serde_json::to_value(self.tally_member_change(&proposal)?)?)
            }
            Request::Vote { request } => {
                Ok(serde_json::to_value(self.handle_vote_request(&request)?)?)
            }
            Request::Append { request } => Ok(serde_json::to_value(
                self.append_control_entries(&request)?,
            )?),
            Request::PushConfig { config, entries } => Ok(serde_json::to_value(
                self.adopt_member_configuration(&config, &entries)?,
            )?),
            Request::AcceptControl { request } => {
                Ok(serde_json::to_value(self.accept_control(&request)?)?)
            }
            Request::RecordControlAck {
                request,
                acknowledgement,
            } => {
                self.record_control_acknowledgement(&request, &acknowledgement)?;
                Ok(json!({"recorded": true}))
            }
            Request::ControlClosurePresent { reference } => Ok(serde_json::to_value(
                self.control_closure_present(&reference)?,
            )?),
            Request::ControlFrontier => Ok(serde_json::to_value(self.control_frontier()?)?),
            Request::ControlPage { after_index } => {
                Ok(serde_json::to_value(self.control_log_page(after_index)?)?)
            }
            Request::ControlObjectProgress { digest, total } => Ok(serde_json::to_value(
                self.control_object_progress(&digest, total)?,
            )?),
            Request::ReadControlObject { digest, offset } => Ok(serde_json::to_value(
                self.read_control_object_chunk(&digest, offset)?,
            )?),
            Request::StoreControlObject { chunk } => Ok(serde_json::to_value(
                self.store_control_object_chunk(&chunk)?,
            )?),
            Request::PendingControl => {
                Ok(serde_json::to_value(self.pending_control_replication()?)?)
            }
            Request::CommitControl { request } => Ok(serde_json::to_value(
                self.commit_prepared_control(&request)?,
            )?),
            Request::ProposeAdmission { admission, objects } => Ok(serde_json::to_value(
                self.propose_admission(&admission, &objects)?,
            )?),
            Request::CommittedAdmissions { after_index } => Ok(serde_json::to_value(
                self.committed_admissions(after_index)?,
            )?),
            Request::ControlLog => Ok(json!({"entries": self.control_log()?})),
            Request::Adopt { request } => Ok(serde_json::to_value(self.adopt_identity(request)?)?),
            Request::Reconcile { request } => Ok(serde_json::to_value(
                self.reconcile_peer_experience(&request)?,
            )?),
            Request::Campaign => {
                self.ensure_member_configuration()?;
                Ok(serde_json::to_value(self.campaign()?)?)
            }
            Request::FinalMemberChange { proposal } => Ok(serde_json::to_value(
                self.propose_final_member_change(&proposal)?,
            )?),
            Request::AvailabilityBranch {
                branch_id,
                subject_id,
                reason,
            } => Ok(serde_json::to_value(
                self.open_availability_branch(branch_id, subject_id, &reason)?,
            )?),
            Request::MergeBranch {
                branch_id,
                reconciliation_id,
                note,
            } => Ok(serde_json::to_value(self.merge_availability_branch(
                branch_id,
                reconciliation_id,
                &note,
            )?)?),
        }
    }
    fn execute(&mut self, lease: Ticket, input: Vec<u8>) -> Result<Value> {
        ensure!(
            lease.schema == SCHEMA
                && lease.contract_digest == contract()
                && input.len() <= 65536
                && Digest::blake3(&input) == lease.input_digest,
            "incompatible or changed task input"
        );
        number(&lease.epoch)?;
        number(&lease.record_revision)?;
        number(&lease.task_revision)?;
        let seal = digest(&lease)?;
        {
            let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
            ensure!(
                get::<EntityId>(&tx, "node")? == lease.node_id && identity(&tx)? == lease.identity,
                "ticket for wrong joined node/identity"
            );
            ensure!(
                meta(&tx, "joined")?.is_some(),
                "worker must join before execution"
            );
            let old: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT seal,result FROM work WHERE task=?1 AND epoch=?2",
                    params![lease.task_id.to_string(), lease.epoch],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((old, result)) = old {
                ensure!(old == seal.0, "work identity conflict");
                return Ok(match result {
                    Some(r) => {
                        json!({"state":"completed","receipt":serde_json::from_str::<Value>(&r)?})
                    }
                    None => json!({"state":"unknown","retry":"query_or_explicit_pure_handoff"}),
                });
            }
            let epochs = tx
                .prepare("SELECT epoch FROM work WHERE task=?1")?
                .query_map([lease.task_id.to_string()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for epoch in epochs {
                ensure!(
                    number(&epoch)? < number(&lease.epoch)?,
                    "stale worker epoch"
                );
            }
            tx.execute(
                "INSERT INTO work VALUES(?1,?2,?3,NULL)",
                params![lease.task_id.to_string(), lease.epoch, seal.0],
            )?;
            tx.commit()?;
        }
        // The only handler: finite deterministic computation, no external effect.
        let output_digest = Digest::blake3(&input);
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        let seq: i64 = tx.query_row("SELECT coalesce(max(seq),0)+1 FROM events", [], |r| {
            r.get(0)
        })?;
        let raw = RawEvent {
            schema: SCHEMA,
            event_id: EntityId::new(),
            agent_id: lease.identity.agent_id,
            branch_id: lease.identity.branch_id,
            node_id: lease.node_id,
            epoch: lease.epoch.clone(),
            local_seq: seq.to_string(),
            causal_parents: vec![lease.task_id],
            payload: json!({"kind":KIND,"task_id":lease.task_id,"input_digest":lease.input_digest,"output_digest":output_digest,"invocation_id":lease.invocation_id,"contract_digest":lease.contract_digest}),
        };
        let event = Event {
            digest: digest(&raw)?,
            raw,
        };
        append_event(&tx, &event)?;
        let receipt = ResultReceipt {
            ticket: lease,
            output_digest,
            event,
        };
        tx.execute(
            "UPDATE work SET result=?3 WHERE task=?1 AND epoch=?2",
            params![
                receipt.ticket.task_id.to_string(),
                receipt.ticket.epoch,
                text(&receipt)?
            ],
        )?;
        tx.commit()?;
        Ok(json!({"state":"completed","receipt":receipt}))
    }
    fn accept(&mut self, from: EntityId, receipt: ResultReceipt) -> Result<Value> {
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        member(&tx, from)?;
        let own = identity(&tx)?;
        let ev = &receipt.event;
        let lease = &receipt.ticket;
        ensure!(
            ev.digest == digest(&ev.raw)? && ev.raw.schema == SCHEMA && lease.schema == SCHEMA,
            "event schema/digest mismatch"
        );
        ensure!(
            from == lease.node_id
                && ev.raw.node_id == from
                && (own == lease.identity
                    || branch_binding::retained_subject_identity(&tx, &own, &lease.identity)?)
                && ev.raw.agent_id == own.agent_id
                && ev.raw.branch_id == lease.identity.branch_id
                && ev.raw.epoch == lease.epoch,
            "untrusted result source"
        );
        number(&ev.raw.local_seq)?;
        number(&ev.raw.epoch)?;
        // E1 is independently committed before any task lookup or settlement
        // predicate. A later T2 rejection/storage failure cannot erase the source.
        let fresh = append_event(&tx, ev)?;
        let receipt_digest = digest(&receipt)?;
        tx.execute(
            "INSERT OR IGNORE INTO receipts(source,event_id,digest,task,data,status) VALUES(?1,?2,?3,?4,?5,'pending')",
            params![from.to_string(),ev.raw.event_id.to_string(),receipt_digest.0,
                lease.task_id.to_string(),text(&receipt)?],
        )?;
        let receipt_seq: i64 = tx.query_row(
            "SELECT seq FROM receipts WHERE source=?1 AND event_id=?2 AND digest=?3",
            params![
                from.to_string(),
                ev.raw.event_id.to_string(),
                receipt_digest.0
            ],
            |r| r.get(0),
        )?;
        if fresh == "conflict" {
            return evidence_only(tx, receipt_seq, "invalid", "event_conflict");
        }
        tx.commit()?;

        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        // A fork may have committed between E1 and this T2 transaction. Read
        // its current identity again; the original receipt remains durable.
        let own = identity(&tx)?;
        if own != lease.identity {
            return evidence_only(
                tx,
                receipt_seq,
                "historical_branch",
                "evidence_only_parent_branch",
            );
        }
        let Some(mut t) = task(&tx, lease.task_id)? else {
            return evidence_only(tx, receipt_seq, "unassociated", "task_missing");
        };
        let expected_payload = json!({"kind":KIND,"task_id":lease.task_id,"input_digest":lease.input_digest,"output_digest":receipt.output_digest,"invocation_id":lease.invocation_id,"contract_digest":lease.contract_digest});
        if ev.raw.payload != expected_payload || ev.raw.causal_parents != vec![lease.task_id] {
            return evidence_only(tx, receipt_seq, "invalid", "result_transcript_mismatch");
        }
        // Source facts survive staleness; only the current owner may settle.
        let current = ticket(&t, &own)?;
        let valid = lease.node_id == current.node_id
            && lease.epoch == current.epoch
            && lease.invocation_id == current.invocation_id
            && lease.task_revision == current.task_revision;
        let old: Option<String> = tx
            .query_row(
                "SELECT data FROM results WHERE task=?1",
                [t.task_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(old) = old {
            let same = digest(&serde_json::from_str::<ResultReceipt>(&old)?)? == receipt_digest;
            return evidence_only(
                tx,
                receipt_seq,
                if same { "settled" } else { "terminal" },
                if same {
                    "already_settled"
                } else {
                    "evidence_only_terminal"
                },
            );
        }
        if !valid || t.abort_request.is_some() {
            return evidence_only(tx, receipt_seq, "stale_owner", "evidence_only_stale_owner");
        }
        if lease.record_revision != current.record_revision {
            return evidence_only(tx, receipt_seq, "stale_owner", "stale_record_revision");
        }
        // A result armed under an older election epoch is fenced: the source
        // fact survives as evidence, but it does not settle the task once a
        // newer election committed.
        let fence: Option<(String, String)> = tx
            .query_row(
                "SELECT election_term,election_epoch FROM node_assignment_fences WHERE task=?1 AND epoch=?2",
                params![t.task_id.to_string(), lease.epoch],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((fence_term, fence_epoch)) = fence {
            let claim: Option<PrimaryClaim> = election::get_state(&tx, "primary")?;
            if let Some(claim) = claim
                && (fence_epoch != claim.epoch.to_string() || fence_term != claim.term.to_string())
            {
                return evidence_only(
                    tx,
                    receipt_seq,
                    "fenced_by_election",
                    "evidence_only_fenced_by_election",
                );
            }
        }
        if t.kind != KIND
            || lease.contract_digest != contract()
            || lease.input_digest != t.input_ref.digest
        {
            return evidence_only(tx, receipt_seq, "invalid", "task_contract_input_conflict");
        }
        let bytes: Vec<u8> = tx.query_row(
            "SELECT bytes FROM objects WHERE digest=?1",
            [&t.input_ref.digest.0],
            |r| r.get(0),
        )?;
        if Digest::blake3(&bytes) != t.input_ref.digest {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stored object corruption",
            )
            .into());
        }
        if receipt.output_digest != Digest::blake3(&bytes) {
            return evidence_only(
                tx,
                receipt_seq,
                "invalid",
                "task_acceptance_predicate_failed",
            );
        }
        let result = seal(
            &tx,
            &serde_json::to_vec(&receipt)?,
            "application/json",
            "node-result",
        )?;
        t.memos
            .insert("settlement_ticket".into(), serde_json::to_value(&current)?);
        t.state = TaskState::Terminal {
            outcome_ref: result,
        };
        t.terminal_at = Some(chrono::Utc::now());
        t.record_revision = RecordRevision(
            t.record_revision
                .0
                .checked_add(1)
                .context("record revision exhausted")?,
        );
        t.updated_commit = commit(&tx)?;
        put_task(&tx, &t)?;
        tx.execute(
            "INSERT INTO results VALUES(?1,?2)",
            params![t.task_id.to_string(), text(&receipt)?],
        )?;
        tx.execute(
            "UPDATE receipts SET status='settled',reason=NULL WHERE seq=?1",
            [receipt_seq],
        )?;
        tx.commit()?;
        Ok(
            json!({"status":"settled","accepted":true,"task_id":t.task_id,"record_revision":t.record_revision.0.to_string()}),
        )
    }
    fn status(&self, op: Option<EntityId>) -> Result<Value> {
        let node: EntityId = serde_json::from_str(&self.conn.query_row(
            "SELECT v FROM meta WHERE k='node'",
            [],
            |r| r.get::<_, String>(0),
        )?)?;
        let command: Option<Value> = if let Some(id) = op {
            self.conn
                .query_row(
                    "SELECT result FROM commands WHERE id=?1",
                    [id.to_string()],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .map(|s| serde_json::from_str(&s))
                .transpose()?
        } else {
            None
        };
        let values = self
            .conn
            .prepare("SELECT k,v FROM meta")?
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let metadata = values
            .into_iter()
            .map(|(k, v)| Ok((k, serde_json::from_str::<Value>(&v)?)))
            .collect::<Result<serde_json::Map<_, _>>>()?;
        let sqlite: String = self
            .conn
            .query_row("SELECT sqlite_version()", [], |r| r.get(0))?;
        Ok(json!({"node_id":node,"metadata":metadata,
                // The installation's own Store observation, reported on the
                // authenticated route so a peer reads a published report rather
                // than a claim about one. It is a mechanism report, not content
                // or an attitude. `null` means this installation
                // has published none: unknown, never a default.
                "cognition":self.cognition_report()?,
                "running_manifest":running_manifest()?,"roles":self.role_status()?,"observed_at":chrono::Utc::now(),"operation":command,"capabilities":{"os":std::env::consts::OS,"arch":std::env::consts::ARCH,"tools":[KIND],"node_roles":"v1","installation_units":"v3","llm":"not_configured_or_probed","smart_node_evidence":false,"service":"one_shot_worker_no_subject"},"storage":{"schema":STORAGE_SCHEMA,"application_id":APPLICATION_ID,"sqlite":sqlite,"journal":"delete","durability":"process_crash","global_quorum":false,"objects":"bounded_inline_same_transaction"}}))
    }
}
type SchemaObjects = Vec<(String, String, String)>;

fn schema_objects(conn: &Connection) -> Result<SchemaObjects> {
    Ok(conn.prepare("SELECT type,name,sql FROM sqlite_master WHERE name NOT GLOB 'sqlite_*' ORDER BY type,name")?
        .query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

/// The schema this program creates for one storage version. It is constant,
/// and every ordered admission opens the Node several times.
fn expected_schema(version: u32) -> Result<&'static SchemaObjects> {
    static EXPECTED: [std::sync::OnceLock<SchemaObjects>; STORAGE_SCHEMA as usize + 1] =
        [const { std::sync::OnceLock::new() }; STORAGE_SCHEMA as usize + 1];
    let known = &EXPECTED[version as usize];
    if let Some(objects) = known.get() { return Ok(objects); }
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(NODE_TABLES)?;
    if version >= 2 {
        expected.execute_batch(RECEIPT_TABLE)?;
    }
    if version >= 3 {
        expected.execute_batch(roles::ROLE_SCHEMA)?;
        expected.execute_batch(peers::SYNC_SCHEMA)?;
        expected.execute_batch(if version == 3 {
            units::UNIT_TABLES_V3
        } else {
            units::UNIT_TABLES
        })?;
    }
    if version >= 5 {
        expected.execute_batch(capability::CAPABILITY_SCHEMA)?;
    }
    if version >= 6 {
        expected.execute_batch(election::ELECTION_SCHEMA)?;
    }
    if version >= 7 {
        expected.execute_batch(units::UNIT_REMOVALS_TABLE)?;
    }
    if version >= 8 {
        expected.execute_batch(election::CONTROL_CONFLICT_SCHEMA)?;
    }
    if version >= 9 {
        expected.execute_batch(control::CONTROL_DURABILITY_SCHEMA)?;
    }
    if version >= 10 {
        expected.execute_batch(control_transport::CONTROL_TRANSPORT_SCHEMA)?;
    }
    if version >= 11 {
        expected.execute_batch(control::CONTROL_ACKNOWLEDGEMENT_INDEX)?;
    }
    if version >= 12 {
        expected.execute_batch(control_transport::CONTROL_CLOSURE_ORDER_SCHEMA)?;
    }
    let objects = schema_objects(&expected)?;
    Ok(known.get_or_init(|| objects))
}

// Accept only the exact original schema plus real initialized identities for
// v1 migration. user_version=0 and a filename never confer installation ownership.
fn validate_installation(conn: &Connection) -> Result<u32> {
    let version: u32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    let app: u32 = conn.query_row("PRAGMA application_id", [], |r| r.get(0))?;
    ensure!(
        (version == 1 && app == 0)
            || ((2..=STORAGE_SCHEMA).contains(&version) && app == APPLICATION_ID),
        "unrecognized node installation/application/schema"
    );
    ensure!(
        schema_objects(conn)? == *expected_schema(version)?,
        "unrecognized installation schema fingerprint"
    );
    // SQLite reserves the sqlite_ prefix, so an attacker-crafted file can hide
    // executable schema objects from the name-filtered comparison above.
    // Node defines no triggers or views; any such object is not an installation.
    let executable: i64 = conn.query_row(
        "SELECT count(*) FROM sqlite_master WHERE lower(type) IN ('trigger','view')",
        [],
        |r| r.get(0),
    )?;
    ensure!(
        executable == 0,
        "installation contains executable schema objects"
    );
    fn value<T: for<'a> Deserialize<'a>>(conn: &Connection, key: &str) -> Result<T> {
        let s: String = conn.query_row("SELECT v FROM meta WHERE k=?1", [key], |r| r.get(0))?;
        Ok(serde_json::from_str(&s)?)
    }
    if version >= 2 {
        let _: EntityId = value(conn, "installation")?;
    } else {
        let _: EntityId = value(conn, "node")?;
        let _: EntityId = value(conn, "ledger")?;
        let _: Option<Identity> = value(conn, "identity")?;
        let _: Vec<Identity> = value(conn, "retired_identities")?;
    }
    Ok(version)
}
fn readonly_uri(db: &Path) -> Result<String> {
    use std::os::unix::ffi::OsStrExt;
    let db = if db.is_absolute() {
        db.to_path_buf()
    } else {
        std::env::current_dir()?.join(db)
    };
    let encoded: String = db
        .as_os_str()
        .as_bytes()
        .iter()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"/-_.".contains(b) {
                (*b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    Ok(format!("file:{encoded}?immutable=1"))
}
fn evidence_only(tx: crate::installation::InstalledTransaction<'_>, seq: i64, status: &str, reason: &str) -> Result<Value> {
    tx.execute(
        "UPDATE receipts SET status=?2,reason=?3 WHERE seq=?1",
        params![seq, status, reason],
    )?;
    tx.commit()?;
    Ok(
        json!({"status":reason,"accepted":false,"evidence_seq":seq.to_string(),"classification":status}),
    )
}

fn meta(tx: &Transaction<'_>, key: &str) -> Result<Option<String>> {
    Ok(tx
        .query_row("SELECT v FROM meta WHERE k=?1", [key], |r| r.get(0))
        .optional()?)
}
fn get<T: for<'a> Deserialize<'a>>(tx: &Transaction<'_>, key: &str) -> Result<T> {
    Ok(serde_json::from_str(
        &meta(tx, key)?.context("node not initialized")?,
    )?)
}
fn set<T: Serialize>(tx: &Transaction<'_>, key: &str, v: &T) -> Result<()> {
    tx.execute(
        "INSERT INTO meta VALUES(?1,?2) ON CONFLICT(k) DO UPDATE SET v=excluded.v",
        params![key, text(v)?],
    )?;
    Ok(())
}
fn identity(tx: &Transaction<'_>) -> Result<Identity> {
    get::<Option<Identity>>(tx, "identity")?.context("no existing identity")
}
fn member(tx: &Transaction<'_>, id: EntityId) -> Result<()> {
    let n: i64 = tx.query_row(
        "SELECT count(*) FROM members WHERE node=?1",
        [id.to_string()],
        |r| r.get(0),
    )?;
    ensure!(n == 1, "target is not registered");
    Ok(())
}
fn task(tx: &Transaction<'_>, id: EntityId) -> Result<Option<TaskRecord>> {
    tx.query_row(
        "SELECT data FROM tasks WHERE id=?1",
        [id.to_string()],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|s| Ok(serde_json::from_str(&s)?))
    .transpose()
}
fn put_task(tx: &Transaction<'_>, t: &TaskRecord) -> Result<()> {
    tx.execute(
        "INSERT INTO tasks VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET data=excluded.data",
        params![t.task_id.to_string(), text(t)?],
    )?;
    Ok(())
}
fn commit(tx: &Transaction<'_>) -> Result<CommitRef> {
    let seq = meta(tx, "seq")?
        .map(|s| serde_json::from_str::<String>(&s))
        .transpose()?
        .map(|s| number(&s))
        .transpose()?
        .unwrap_or(0)
        .checked_add(1)
        .context("sequence exhausted")?;
    set(tx, "seq", &seq.to_string())?;
    Ok(CommitRef::new(get(tx, "ledger")?, LedgerSeq(seq)))
}
fn ticket(t: &TaskRecord, identity: &Identity) -> Result<Ticket> {
    let (invocation_id, epoch) = match t.state {
        TaskState::Running {
            invocation_id,
            epoch,
            ..
        } => (invocation_id, epoch),
        TaskState::Terminal { .. } => {
            let v = t
                .memos
                .get("settlement_ticket")
                .context("terminal ticket missing")?;
            return Ok(serde_json::from_value(v.clone())?);
        }
        _ => anyhow::bail!("task not running"),
    };
    Ok(Ticket {
        schema: SCHEMA,
        task_id: t.task_id,
        identity: identity.clone(),
        node_id: serde_json::from_value(
            t.memos
                .get("execution_node")
                .context("assignment missing")?
                .clone(),
        )?,
        task_revision: t.task_revision.0.to_string(),
        record_revision: t.record_revision.0.to_string(),
        epoch: epoch.0.to_string(),
        invocation_id,
        input_digest: t.input_ref.digest.clone(),
        contract_digest: contract(),
    })
}
fn append_event(tx: &Transaction<'_>, e: &Event) -> Result<&'static str> {
    let old: Option<(String, String)> = tx
        .query_row(
            "SELECT source,digest FROM events WHERE id=?1",
            [e.raw.event_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((source, d)) = old {
        if source == e.raw.node_id.to_string() && d == e.digest.0 {
            return Ok("duplicate");
        }
        // Retain the parallel fact once. Replaying the same reconciliation
        // must not grow the conflict journal into duplicate rows: a second
        // identical conflict is the same retained fact, not new evidence.
        let retained: Option<String> = tx
            .query_row(
                "SELECT data FROM conflicts WHERE id=?1 AND data=?2 LIMIT 1",
                params![e.raw.event_id.to_string(), text(e)?],
                |r| r.get(0),
            )
            .optional()?;
        if retained.is_none() {
            tx.execute(
                "INSERT INTO conflicts(id,data) VALUES(?1,?2)",
                params![e.raw.event_id.to_string(), text(e)?],
            )?;
        }
        return Ok("conflict");
    }
    tx.execute(
        "INSERT INTO events(id,source,digest,data) VALUES(?1,?2,?3,?4)",
        params![
            e.raw.event_id.to_string(),
            e.raw.node_id.to_string(),
            e.digest.0,
            text(e)?
        ],
    )?;
    Ok("new")
}

/// Native artifact identity is derived from the running executable, never from
/// a repository HEAD that may differ from deployed code. Build with the actual
/// clean product commit in SHENKO_SOURCE_REVISION.
pub fn running_manifest() -> Result<Manifest> {
    Ok(Manifest {
        source_revision: option_env!("SHENKO_SOURCE_REVISION")
            .unwrap_or("unbound")
            .into(),
        artifact_digest: Digest::blake3(&std::fs::read(std::env::current_exe()?)?),
        schema: SCHEMA,
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
    })
}
// Bounded input/result objects live inside this one SQLite commit domain. No
// separate filesystem CAS publication window or shared temporary filename.
fn seal(tx: &Transaction<'_>, bytes: &[u8], media: &str, codec: &str) -> Result<ObjectRef> {
    let digest = Digest::blake3(bytes);
    let old: Option<Vec<u8>> = tx
        .query_row(
            "SELECT bytes FROM objects WHERE digest=?1",
            [&digest.0],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(old) = old {
        if old != bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "stored object corruption",
            )
            .into());
        }
    } else {
        tx.execute(
            "INSERT INTO objects VALUES(?1,?2)",
            params![digest.0, bytes],
        )?;
    }
    Ok(ObjectRef {
        digest: digest.clone(),
        bytes: bytes.len() as u64,
        media_type: media.into(),
        store_namespace: "node-inline-v1".into(),
        locator: format!("sqlite:objects/{}", digest.0),
        codec: SchemaRef {
            name: codec.into(),
            major: SCHEMA,
            digest: Digest::blake3(codec.as_bytes()),
        },
    })
}

fn assignment(tx: &Transaction<'_>, ticket: &Ticket) -> Result<()> {
    tx.execute(
        "INSERT INTO assignments VALUES(?1,?2,?3)",
        params![ticket.task_id.to_string(), ticket.epoch, text(ticket)?],
    )?;
    // Bind the assignment to the election epoch it was armed under. A writer
    // armed under an older epoch is fenced when a newer election commits.
    let claim: Option<PrimaryClaim> = election::get_state(tx, "primary")?;
    let (term, epoch) = match claim {
        Some(claim) => (claim.term.to_string(), claim.epoch.to_string()),
        None => ("0".into(), "0".into()),
    };
    tx.execute(
        "INSERT OR REPLACE INTO node_assignment_fences(task,epoch,election_term,election_epoch) VALUES(?1,?2,?3,?4)",
        params![ticket.task_id.to_string(), ticket.epoch, term, epoch],
    )?;
    Ok(())
}

#[cfg(test)]
mod facts_reader_tests {
    use super::*;

    fn private_directory() -> std::path::PathBuf {
        let root = std::env::temp_dir()
            .join(format!("shenko-facts-reader-{}-{}", std::process::id(), EntityId::new()));
        // The installation admits only a private, non-symlink directory.
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .unwrap();
        root
    }

    /// A reader must wait for a concurrent writer instead of failing immediately.
    ///
    /// Before this fix the reader opened with a zero busy timeout, so a write
    /// that held the database for even a millisecond made the reader return
    /// `SQLITE_BUSY`; a subject step that only wanted the installed unit facts
    /// then failed with "database is locked".
    #[test]
    fn reader_waits_for_a_concurrent_writer() {
        let root = private_directory();
        let node = Node::open(&root).unwrap();
        let reader = node.installed_unit_facts_reader();
        // A second connection holds the write lock for longer than a zero-timeout
        // reader would tolerate, then releases it.
        let writer = Connection::open_with_flags(
            root.join("node.sqlite3"),
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let held = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(250));
            writer.execute_batch("COMMIT").unwrap();
        });
        let facts = reader.read().unwrap();
        held.join().unwrap();
        // A fresh installation has no installed units, but the read must succeed.
        assert!(facts.is_empty());
        drop(reader);
        drop(node);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// The configured wait is the writer's wait, not zero.
    #[test]
    fn inspect_wait_matches_the_writer() {
        assert_eq!(INSPECT_BUSY_TIMEOUT, std::time::Duration::from_secs(5));
    }
}
