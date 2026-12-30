//! Model-independent cognition/package replication over the node's real SSH path.
use anyhow::{Context, Result, bail, ensure};
use clap::Subcommand;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_node::{
    AdoptRequest, CognitionObservation, CognitionOrigin, CognitionScope, CognitionSnapshotReport,
    FencingToken, MemberChangeRequest, MemberChangeRound, Node, NodeCapabilityProfile, NodeRole,
    PeerExperience, SyncConfirmation, SyncPeer, UnitExport, UnitRequest, VoteOutcome, VoteResponse,
};
use shenko_store::{
    cognition::{
        CognitionAck, CognitionExport, CognitionImportOptions, CognitionReceipt,
        CognitionSnapshotOptions,
    },
    store::Store,
};
use shenko_types::{ids::EntityId, object::Digest};
use std::{
    collections::BTreeSet,
    io::{BufRead, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[path = "component_runtime.rs"]
mod component_runtime;
pub use component_runtime::{RuntimeSelection, establish_runtime, confirm_component_authority};
pub(crate) use component_runtime::{check_selection, join_heartbeat};
#[path = "native_evidence_sync.rs"]
mod native_evidence_sync;
#[path = "replication_worker.rs"]
mod replication_worker;
pub(crate) use replication_worker::{ReplicationWorker, spawn_runtime};
use replication_worker::ReplicationPass;

const MAGIC: &[u8] = b"shenko-node-sync/2\n";
const MAX_HEADER: u64 = 64 * 1024 * 1024;

/// An authenticated remote command answered, even if its protocol response
/// was unusable. Such an error is not evidence that this node is isolated.
#[derive(Debug)]
struct PeerResponded;

impl std::fmt::Display for PeerResponded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("authenticated peer responded without a usable receipt")
    }
}
impl std::error::Error for PeerResponded {}

/// A connected node that did not win remains a resident follower. Its next
/// observation catches up without recampaigning against a reachable leader.
#[derive(Debug)]
pub struct PrimaryNotSelected(String);

impl std::fmt::Display for PrimaryNotSelected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "local subject runtime was not selected: {}", self.0)
    }
}
impl std::error::Error for PrimaryNotSelected {}

#[derive(Debug, Subcommand)]
pub enum SyncCommand {
    /// Local durable facts, unacknowledged changes and verified peer watermarks.
    Status,
    /// Query this installation's real Node identity, without starting a model.
    Identity,
    /// Discover a credential-accessible peer and persist its actual Node ID.
    Enroll {
        host: String,
        #[arg(long)]
        remote_data_dir: PathBuf,
        #[arg(long, default_value = "shenko")]
        remote_binary: String,
        #[arg(long)]
        workspace: Vec<PathBuf>,
        #[arg(long)]
        remote_workspace_root: Option<PathBuf>,
    },
    /// Stream a verified recovery closure and installation packages to stdout.
    Export {
        #[arg(long)]
        peer_id: Option<EntityId>,
        #[arg(long)]
        workspace: Vec<PathBuf>,
    },
    /// Verify/import stdin and emit a receipt; does not dispatch imported work.
    Receive {
        #[arg(long)]
        workspace_root: Option<PathBuf>,
    },
    /// Record the receiver's exact verified receipt from stdin.
    Ack,
    /// Reconcile configured peers once; an interrupted transfer remains debt.
    Push,
    /// Pull original first native E1 facts from an authenticated peer. This
    /// does not claim tasks, choose control actions or repeat external effects.
    Evidence {
        #[arg(long)]
        peer: EntityId,
    },
    /// Verified election, membership and authority facts of this Node's domain.
    Election {
        #[command(subcommand)]
        command: ElectionCommand,
    },
    /// Committed member configuration and membership changes by quorum.
    Members {
        #[command(subcommand)]
        command: MembersCommand,
    },
    /// Adopt a verified existing self; the local experience is retained.
    Adopt {
        #[arg(long)]
        identity_file: PathBuf,
        /// Node ID whose authenticated channel vouched for the identity.
        #[arg(long)]
        trusted_node: EntityId,
        /// How the trusted identity was actually verified.
        #[arg(long)]
        provenance: String,
        #[arg(long)]
        reason: String,
    },
    /// Merge a configured peer's verified experience as parallel facts.
    Reconcile {
        #[arg(long)]
        peer: EntityId,
    },
    /// Rejoin the domain after a partition: merge the peer's experience,
    /// archive the partition branch with the merge fact, and report the
    /// domain's committed authority.
    Rejoin {
        #[arg(long)]
        peer: EntityId,
        #[arg(
            long,
            default_value = "rejoined the verified peer and merged the partition branch"
        )]
        note: String,
    },
    /// List captured raw recovery sources; no provider is activated.
    Sources,
    /// Extract a retained data database at a new path without replaying it.
    RecoverSource {
        source_id: String,
        #[arg(long)]
        output: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
pub enum ElectionCommand {
    /// Print the committed election, membership and authority facts.
    Status,
    /// Campaign for primary: solicit member votes, commit the claim on quorum.
    Campaign,
}

#[derive(Debug, Subcommand)]
pub enum MembersCommand {
    /// Show the committed member configuration and its quorum requirement.
    Show,
    /// Propose adding members; joint then final configuration on quorum.
    Add { node_ids: Vec<EntityId> },
    /// Propose removing members; joint then final configuration on quorum.
    Remove { node_ids: Vec<EntityId> },
    /// Push the committed configuration and control log to one peer.
    Push {
        #[arg(long)]
        peer: EntityId,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Header {
    schema: u32,
    source_node_id: EntityId,
    units: Vec<UnitExport>,
    /// Self-declared capability facts of the sending Node. Facts, not
    /// liveness, election authority or model reachability.
    capabilities: NodeCapabilityProfile,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    receiver_node_id: EntityId,
    units_fingerprint: Digest,
    cognition_ack: CognitionAck,
    unit_statuses: Vec<Value>,
    /// Receiver's self-declared capability facts at receipt time.
    capabilities: NodeCapabilityProfile,
}

pub fn open_node(data_dir: &Path, store: &Store) -> Result<Node> {
    crate::runtime_branches::repair_pending_projection(data_dir, store)?;
    let identity = bound_subject_identity(store)?;
    open_node_inner(data_dir, identity, true)
}

/// The subject identity this installation's durable facts currently bind, if
/// exactly one local subject exists. The binding is projected from committed
/// genesis/head facts; nothing writes it directly.
pub(crate) fn bound_subject_identity(store: &Store) -> Result<Option<shenko_node::Identity>> {
    Ok(store
        .installation_binding()?
        .subject
        .map(|subject| shenko_node::Identity {
            agent_id: subject.agent_id,
            branch_id: subject.branch_id,
            origin_proof: subject.origin_proof,
        }))
}

/// Node opener for the adoption command: adoption is the operation that
/// reconciles a node/subject divergence, so it must not deadlock on the
/// binding equality check that every other path enforces. The command's own
/// coherence check — `ensure_adopt_is_coherent` — runs before any adoption
/// is recorded.
fn open_node_for_adoption(data_dir: &Path, store: &Store) -> Result<Node> {
    let identity = bound_subject_identity(store)?;
    open_node_inner(data_dir, identity, false)
}

fn open_node_inner(
    data_dir: &Path,
    identity: Option<shenko_node::Identity>,
    enforce_subject_binding: bool,
) -> Result<Node> {
    let mut node = Node::open_timed(&data_dir.join("node"), shenko_store::timing::Phase::new)?;
    if node.local_node_id()?.is_none() {
        node.handle(shenko_node::Request::Initialize {
            node_id: EntityId::new(),
            identity: identity.clone(),
        })?;
    } else if let Some(identity) = identity {
        match node.local_identity()? {
            Some(old) => ensure!(
                !enforce_subject_binding || old == identity,
                "Node/subject branch differs; reconcile retained partition facts before adoption"
            ),
            None => {
                let id = node.local_node_id()?.context("node not initialized")?;
                node.handle(shenko_node::Request::Join {
                    operation_id: EntityId::new(),
                    expected_node: id,
                    identity,
                    manifest: shenko_node::running_manifest()?,
                })?;
            }
        }
    }
    Ok(node)
}

/// The installation-level half of `adopt_identity`: the node may
/// adopt the trusted identity only when the store's subject binding stays
/// coherent with it — either no local subject is bound yet (the node carries
/// the adopted self until the subject's retained facts arrive; the binding
/// is derived from durable subject facts, never written speculatively), or
/// the trusted identity IS the bound self, which is also the path that
/// re-converges an already diverged node/binding pair. Any other adoption
/// would report success while leaving `open_node`'s binding check broken on
/// every later start, so it is refused before the node is touched.
fn ensure_adopt_is_coherent(
    store: &Store,
    trusted: &shenko_node::Identity,
    operation: &str,
) -> Result<()> {
    if let Some(bound) = bound_subject_identity(store)? {
        ensure!(
            bound == *trusted,
            "{operation} refused: this installation's subject is bound to agent {} branch {}, \
             a different self than the trusted identity; the adoption cannot transition the \
             binding without the adopted subject's own durable genesis and retained facts, \
             and succeeding anyway would leave the node diverged from the installation. \
             Reconcile the adopted subject's facts first, or adopt the bound identity to \
             re-converge.",
            bound.agent_id,
            bound.branch_id
        );
    }
    Ok(())
}

fn options(data_dir: &Path, workspace_roots: Vec<PathBuf>) -> CognitionSnapshotOptions {
    CognitionSnapshotOptions {
        memory_root: Some(data_dir.join("memory")),
        workspace_roots,
        include_git_history: true,
        // Peer exports do not carry the complete local boundary database.
        local_boundary_preserved: false,
        ..Default::default()
    }
}

/// The scope one Store observation actually covered.
///
/// It is derived from the options that computed the fingerprint, never written
/// by hand, so a report can never claim a coverage its digest does not describe.
fn observation_scope(options: &CognitionSnapshotOptions) -> CognitionScope {
    CognitionScope {
        memory_root: options.memory_root.clone(),
        workspace_roots: options.workspace_roots.clone(),
        include_git_history: options.include_git_history,
        local_boundary_preserved: options.local_boundary_preserved,
    }
}

/// The node-level cognition report scope: this installation's own recovery
/// closure (the managed memory origin and the replicated facts/object
/// closure).
///
/// Workspace roots are per-peer opt-ins: a single node-level report must not
/// depend on whichever peer was pushed last, so a workspace export is reported
/// by that transfer's own receipt instead. `local_boundary_preserved` stays
/// false exactly as peer replication requires.
///
/// Public so an independent reader can recompute the same fingerprint with the
/// installation's own snapshot authority instead of trusting a stored digest.
pub fn cognition_report_options(data_dir: &Path) -> CognitionSnapshotOptions {
    options(data_dir, Vec::new())
}

/// Publish this installation's own Store observation into its Node.
///
/// The fingerprint is computed here, from this installation's Store, using the
/// same cognition snapshot authority the replication ledger uses. The Node
/// cannot compute it — it never opens the Store — so this is the only producer
/// of the peer-visible cognition report. It states a snapshot and the ledger
/// watermark it covered; it is not a liveness, capacity or recoverability
/// claim, and no peer reads it as one. It is a mechanism observation, not
/// cognitive content, an attitude or a confidence.
///
/// Unchanged content publishes nothing new: the Node keeps one revision per
/// observed content digest, so a tick that observes the same bytes returns the
/// same report.
pub fn publish_cognition_report(
    store: &Store,
    node: &mut Node,
    data_dir: &Path,
) -> Result<CognitionSnapshotReport> {
    node.publish_cognition_report(&cognition_observation(store, data_dir, None)?)
}

fn cognition_observation(
    store: &Store, data_dir: &Path, gate: Option<&shenko_store::roots::ClosureGate<'_>>,
) -> Result<CognitionObservation> {
    let options = cognition_report_options(data_dir);
    let (fingerprint, high_water) = store.cognition_fingerprint_with_gate(&options, gate)?;
    Ok(CognitionObservation {
        fingerprint,
        high_water: high_water.0,
        scope: observation_scope(&options),
        observed_at: chrono::Utc::now(),
        provenance:
            "this installation's own Store cognition snapshot over its node-level recovery scope"
                .into(),
    })
}

/// The cognition report a peer's node route reported, bound to the authenticated
/// peer it arrived from.
///
/// `Ok(None)` means the peer's installation never published an observation:
/// that is unknown, and it stays unknown. A report naming a different node than
/// the authenticated route is refused rather than recorded as this peer's.
///
/// Public because it is the whole read side of the boundary: any consumer of a
/// peer's reported status must bind the report to the peer it arrived from, not
/// merely parse it.
pub fn peer_cognition_report(
    peer_id: EntityId,
    status: &Value,
) -> Result<Option<CognitionSnapshotReport>> {
    let Some(reported) = status.get("cognition").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let report: CognitionSnapshotReport =
        serde_json::from_value(reported.clone()).context("peer cognition report")?;
    ensure!(
        report.node_id == peer_id,
        "the peer route reported a cognition report of node {} but the authenticated route is node {peer_id}",
        report.node_id
    );
    Ok(Some(report))
}

fn stage_declared_recovery_sources(data_dir: &Path, store: &Store, node: &Node) -> Result<()> {
    // This component-owned database contains raw accepted events, observations,
    // pending input and gaps. Its account number is data, not a provider grant;
    // no client URL, environment value or credential store is discovered here.
    let ingress = data_dir.join("napcat-ingress.sqlite");
    if ingress.try_exists()? {
        let node_id = node.local_node_id()?.context("node not initialized")?;
        store.stage_sqlite_recovery_source(
            &format!("napcat-ingress:{node_id}"),
            "napcat_ingress",
            &ingress,
            0x534e4947,
            &data_dir.join("cognition-staging"),
        )?;
    }
    Ok(())
}

fn header(node: &mut Node) -> Result<(Vec<u8>, Digest)> {
    let bytes = serde_json::to_vec(&Header {
        schema: 2,
        source_node_id: node.local_node_id()?.context("node not initialized")?,
        units: node.export_installation_units()?,
        capabilities: node.capability_profile()?,
    })?;
    ensure!(
        bytes.len() as u64 <= MAX_HEADER,
        "installation metadata exceeds 64MiB frame"
    );
    let fingerprint = Digest::blake3(&bytes);
    Ok((bytes, fingerprint))
}

fn write_transfer<W: Write>(
    mut writer: W,
    header: &[u8],
    export: &CognitionExport,
) -> Result<CognitionReceipt> {
    writer.write_all(MAGIC)?;
    writer.write_all(header)?;
    writer.write_all(b"\n")?;
    let receipt = export.write_archive(&mut writer)?;
    writer.flush()?;
    Ok(receipt)
}

fn write_peer_transfer(
    writer: impl Write,
    header: &[u8],
    export: &CognitionExport,
    store: &Store,
    peer: EntityId,
    pass: &ReplicationPass,
) -> Result<CognitionReceipt> {
    pass.check()?;
    let sent = write_transfer(writer, header, export)?;
    // The exchange holds the effect lock until this writer joins. Finish
    // recording the flushed send even on cancellation. ACK admission is separate.
    store.note_cognition_export(peer, &sent)?;
    Ok(sent)
}

fn receive<R: Read>(
    reader: R,
    data_dir: &Path,
    store: &Store,
    workspace_root: Option<PathBuf>,
) -> Result<Receipt> {
    let mut reader = BufReader::new(reader);
    let mut magic = vec![0; MAGIC.len()];
    reader.read_exact(&mut magic)?;
    ensure!(magic == MAGIC, "unknown node replication framing");
    let mut bytes = Vec::new();
    (&mut reader)
        .take(MAX_HEADER + 1)
        .read_until(b'\n', &mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_HEADER + 1 && bytes.last() == Some(&b'\n'),
        "incomplete or oversized node metadata"
    );
    bytes.pop();
    let fingerprint = Digest::blake3(&bytes);
    let metadata: Header = serde_json::from_slice(&bytes)?;
    ensure!(metadata.schema == 2, "unsupported node replication schema");
    // Bind the advertised capability facts to the authenticated source Node
    // before importing; the durable advertisement is fact even when the
    // recovery closure itself is later rejected.
    let mut node = open_node(data_dir, store)?;
    ensure!(
        metadata.capabilities.node_id == metadata.source_node_id,
        "capability advertisement does not name the transfer source"
    );
    node.record_peer_capability(
        &metadata.capabilities,
        "received node-sync transfer header over authenticated channel",
    )?;
    // Prepare this installation's own native/WASI home before any imported
    // memory appears; never pretend the source's mount paths are local ones.
    let bootstrap = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
        data_dir: data_dir.to_path_buf(),
        ..Default::default()
    });
    let prepared = bootstrap.prepare(store.installation_id_for_home()?)?;
    prepared.record_local_provisioning(store)?;
    drop(prepared);
    // Cognition validates its entire declared closure before publication. A
    // package failure afterwards leaves local cognition durable but no ACK.
    let outcome = store.import_cognition_archive(
        reader,
        &CognitionImportOptions {
            memory_root: Some(data_dir.join("memory")),
            workspace_root,
            peer_id: Some(metadata.source_node_id),
            // A node sync is peer replication, never the same-installation
            // handover: the importing installation keeps its own context
            // control state.
            local_control_handover: false,
        },
    )?;
    let mut unit_statuses = Vec::with_capacity(metadata.units.len());
    for export in metadata.units {
        let enabled = export.enabled;
        unit_statuses.push(
            node.handle_unit_request(UnitRequest::Import {
                export,
                package_root: data_dir
                    .join("installations")
                    .to_str()
                    .context("installation package root is not UTF-8")?
                    .to_owned(),
                enable: Some(enabled),
            })?,
        );
    }
    let receiver = node.local_node_id()?.context("node not initialized")?;
    Ok(Receipt {
        receiver_node_id: receiver,
        units_fingerprint: fingerprint,
        cognition_ack: outcome.ack(receiver),
        unit_statuses,
        capabilities: node.capability_profile()?,
    })
}

// Quote remote argv as literal POSIX-shell arguments, not executable fragments.
// SSH host configuration/credentials remain node-local; no copied grants.
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn remote_command(peer: &SyncPeer, command: &str) -> String {
    let mut argv = vec![
        peer.remote_binary.clone(),
        "--data-dir".into(),
        peer.remote_data_dir.to_string_lossy().into_owned(),
        "sync".into(),
        command.into(),
    ];
    if command == "receive" {
        if let Some(root) = &peer.remote_workspace_root {
            argv.extend([
                "--workspace-root".into(),
                root.to_string_lossy().into_owned(),
            ]);
        }
    }
    argv.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ")
}

/// The peer's raw node-request entry point: one JSON Request on stdin, one
/// JSON response on stdout. The remote side resolves its own credentials;
/// nothing grant-like crosses this boundary.
fn node_remote_command(peer: &SyncPeer) -> String {
    [
        peer.remote_binary.clone(),
        "--data-dir".into(),
        peer.remote_data_dir.to_string_lossy().into_owned(),
        "node".into(),
    ]
    .iter()
    .map(|s| quote(s))
    .collect::<Vec<_>>()
    .join(" ")
}

fn drain<R: Read>(mut reader: R, limit: usize) -> Result<(Vec<u8>, bool)> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 8192];
    let mut truncated = false;
    loop {
        let count = reader.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        let keep = count.min(limit.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&buffer[..keep]);
        truncated |= keep != count;
    }
    Ok((bytes, truncated))
}

fn stop_transport(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        // SAFETY: this process group was created for this owned SSH invocation;
        // no existing ControlMaster or unrelated process joins it.
        unsafe {
            libc::kill(-(child.id() as libc::pid_t), libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Drain both outputs while streaming stdin. Cancellation requests termination
/// of the owned local transport, never proof of a remote application outcome.
fn exchange<T: Send, F>(
    peer: &SyncPeer,
    command: &str,
    cancel: &CancellationToken,
    write: F,
) -> Result<(T, Vec<u8>)>
where
    F: FnOnce(&mut BufWriter<std::process::ChildStdin>) -> Result<T> + Send,
{
    exchange_remote(peer, &remote_command(peer, command), cancel, write)
}

fn exchange_remote<T: Send, F>(
    peer: &SyncPeer,
    remote: &str,
    cancel: &CancellationToken,
    write: F,
) -> Result<(T, Vec<u8>)>
where
    F: FnOnce(&mut BufWriter<std::process::ChildStdin>) -> Result<T> + Send,
{
    let mut command_process = Command::new("ssh");
    command_process
        .args([
            "-T",
            "-o",
            "BatchMode=yes",
            "-o",
            "StrictHostKeyChecking=yes",
            "-o",
            "ConnectTimeout=8",
            // A peer that accepted the connection and then went silent
            // (suspended VM, wedged sshd) fails within about 30 s instead of
            // holding the caller for the full 120 s budget. Slower than that
            // would keep a dead peer blocking; faster would cut off a peer
            // that is only loaded and slow to answer keepalives.
            "-o",
            "ServerAliveInterval=10",
            "-o",
            "ServerAliveCountMax=3",
            "--",
        ])
        .arg(&peer.ssh_target)
        .arg(remote)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command_process.process_group(0);
    }
    let mut child = command_process.spawn()?;
    let input = child.stdin.take().context("SSH stdin unavailable")?;
    let output = child.stdout.take().context("SSH stdout unavailable")?;
    let error = child.stderr.take().context("SSH stderr unavailable")?;
    std::thread::scope(|scope| -> Result<(T, Vec<u8>)> {
        let writer = scope.spawn(move || {
            let mut input = BufWriter::new(input);
            let result = write(&mut input);
            if result.is_ok() {
                input.flush()?;
            }
            result
        });
        let stdout = scope.spawn(move || drain(output, 1024 * 1024));
        let stderr = scope.spawn(move || drain(error, 64 * 1024));
        let start = Instant::now();
        let mut exited = None;
        let status = loop {
            if exited.is_none() {
                match child.try_wait() {
                    Ok(Some(status)) => exited = Some(status),
                    Err(error) => {
                        stop_transport(&mut child);
                        break Err(error.into());
                    }
                    Ok(None) => {}
                }
            }
            if writer.is_finished() && stdout.is_finished() && stderr.is_finished() {
                if let Some(status) = exited {
                    break Ok(status);
                }
            }
            if cancel.is_cancelled() || start.elapsed() >= Duration::from_secs(120) {
                stop_transport(&mut child);
                break Err(anyhow::anyhow!(
                    "SSH replication interrupted; remote receipt unknown, debt retained"
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let written = writer
            .join()
            .map_err(|_| anyhow::anyhow!("replication writer panicked"))?;
        let (stdout, truncated) = stdout
            .join()
            .map_err(|_| anyhow::anyhow!("replication stdout reader panicked"))??;
        let (stderr, _) = stderr
            .join()
            .map_err(|_| anyhow::anyhow!("replication stderr reader panicked"))??;
        let status = status?;
        if !status.success() {
            let error = anyhow::anyhow!(
                "SSH replication unconfirmed ({}): {}",
                status,
                String::from_utf8_lossy(&stderr)
            );
            // OpenSSH reserves 255 for transport/authentication failure.
            // A different remote exit status proves contact, not authority.
            return Err(if status.code().is_some_and(|code| code != 255) {
                error.context(PeerResponded)
            } else {
                error
            });
        }
        if truncated {
            return Err(
                anyhow::anyhow!("replication receipt exceeded 1MiB; not acknowledged")
                    .context(PeerResponded),
            );
        }
        Ok((written.context(PeerResponded)?, stdout))
    })
}

/// One authenticated node-request round trip over the peer's real SSH path.
/// The response is the peer's durable fact, not a liveness claim.
fn rpc(
    peer: &SyncPeer,
    request: &shenko_node::Request,
    cancel: &CancellationToken,
) -> Result<Value> {
    let bytes = serde_json::to_vec(request)?;
    ensure!(
        bytes.len() <= shenko_node::MAX_NODE_REQUEST,
        "node RPC exceeds the bounded wire frame"
    );
    let ((), response) = exchange_remote(peer, &node_remote_command(peer), cancel, |writer| {
        writer.write_all(&bytes)?;
        Ok(())
    })?;
    serde_json::from_slice(&response)
        .context("decode peer node response")
        .context(PeerResponded)
}

fn rpc_observed(
    peer: &SyncPeer,
    request: &shenko_node::Request,
    cancel: &CancellationToken,
    contacted: &mut BTreeSet<EntityId>,
) -> Result<Value> {
    let result = rpc(peer, request, cancel);
    if result.is_ok()
        || result
            .as_ref()
            .err()
            .is_some_and(|error| error.chain().any(|cause| cause.is::<PeerResponded>()))
    {
        contacted.insert(peer.node_id);
    }
    result
}

fn peer_route(node: &Node, voter: EntityId) -> Result<Option<SyncPeer>> {
    Ok(node
        .sync_peers()?
        .into_iter()
        .find(|state| state.peer.node_id == voter)
        .map(|state| state.peer))
}

/// Ask every voter of a round for its vote over its authenticated route and
/// record each verified response. Unreachable or refusing members are
/// reported; they are never counted.
fn solicit_member_votes(
    node: &mut Node,
    round: &MemberChangeRound,
    cancel: &CancellationToken,
) -> Result<Vec<VoteOutcome>> {
    let mut outcomes = Vec::with_capacity(round.members.len());
    for voter in &round.members {
        let Some(peer) = peer_route(node, *voter)? else {
            outcomes.push(VoteOutcome {
                voter: *voter,
                outcome: "no_route".into(),
                reason: "no registered sync route for this member".into(),
            });
            continue;
        };
        let result: Result<VoteOutcome> = (|| {
            let value = rpc(
                &peer,
                &shenko_node::Request::Vote {
                    request: round.request.clone(),
                },
                cancel,
            )?;
            let response: VoteResponse =
                serde_json::from_value(value).context("decode vote response")?;
            ensure!(
                response.responder_id == *voter,
                "membership response identity differs from the authenticated target route"
            );
            let granted = response.vote_granted;
            let reason = response.reason.clone();
            node.record_vote_response(&round.request, &response)?;
            node.learn_control_prepare(&response, &mut |request| rpc(&peer, &request, cancel))?;
            Ok(VoteOutcome {
                voter: *voter,
                outcome: (if granted { "granted" } else { "refused" }).into(),
                reason,
            })
        })();
        match result {
            Ok(outcome) => outcomes.push(outcome),
            Err(error) => {
                node.fail_sync_peer(&peer, format!("{error:#}"))?;
                outcomes.push(VoteOutcome {
                    voter: *voter,
                    outcome: "unreachable".into(),
                    reason: format!("{error:#}"),
                });
            }
        }
    }
    Ok(outcomes)
}

/// Replicate facts already certified by actual durable acceptors. This is
/// catch-up only; a successful send does not manufacture an acknowledgement.
fn replicate_committed_claim(node: &mut Node, cancel: &CancellationToken) -> Result<Vec<Value>> {
    let Some(config) = node.member_configuration()? else {
        return Ok(Vec::new());
    };
    catch_up_members(
        node,
        &config.voters().into_iter().collect::<Vec<_>>(),
        cancel,
        &mut BTreeSet::new(),
    )
}

/// Drive the separately persisted phase-two request. Each response must come
/// from the route belonging to the identity it claims, and it only counts
/// after Node validates the exact ballot, value, predecessor and membership.
fn replicate_pending_control(
    node: &mut Node,
    cancel: &CancellationToken,
    contacted: &mut BTreeSet<EntityId>,
) -> Result<shenko_node::ControlCommitOutcome> {
    let request = node
        .pending_control_replication()?
        .context("no pending control value to replicate")?;
    let own = node.local_node_id()?.context("node not initialized")?;
    let voters = Node::control_replication_voters(&request)?;
    for voter in &voters {
        if *voter == own {
            continue;
        }
        if cancel.is_cancelled() {
            bail!("control replication cancelled; accepted facts remain durable")
        }
        let Some(peer) = peer_route(node, *voter)? else {
            continue;
        };
        let result: Result<()> = (|| {
            let acknowledgement = node.replicate_control_to(*voter, &request, &mut |request| {
                rpc_observed(&peer, &request, cancel, contacted)
            })?;
            node.record_control_acknowledgement(&request, &acknowledgement)
        })();
        if let Err(error) = result {
            node.fail_sync_peer(&peer, format!("{error:#}"))?;
        }
    }
    let outcome = node.commit_prepared_control(&request)?;
    if outcome.committed {
        // A learner may die after the last acceptance and before this
        // announcement. Its successor recovers the accepted value; no claim
        // is inferred merely from this best-effort dissemination.
        catch_up_members(node, &voters, cancel, contacted)?;
    }
    Ok(outcome)
}

/// Order one Store action before its local admission transaction. The sole
/// caller that created the durable round may receive a fresh permit. Reopen,
/// concurrent retry or finishing another caller's round returns a replay,
/// which may reconcile the original attempt but never sends it again.
pub fn commit_admission(
    data_dir: &Path,
    store: &Store,
    admission: &shenko_types::authority::CommitAdmission,
    objects: impl Iterator<Item = Result<shenko_types::authority::CommitAdmissionObject>>,
    seen: std::sync::Arc<shenko_node::ControlObjectMemory>,
    cancel: &CancellationToken,
) -> Result<shenko_types::authority::CommitAuthorityGrant> {
    let mut node = open_node(data_dir, store)?;
    node.share_object_memory(seen);
    let proposed = node.propose_admission_stream(admission, objects)?;
    if let Some(grant) = proposed.grant {
        return Ok(grant);
    }
    ensure!(
        proposed.pending,
        "control admission has neither a grant nor a pending value"
    );
    let outcome = replicate_pending_control(&mut node, cancel, &mut BTreeSet::new())?;
    if !outcome.committed {
        return Err(shenko_node::ControlAdmissionError::QuorumUnavailable(outcome.reason).into());
    }
    let mut grant = node
        .committed_admission(admission)?
        .context("the recovered control value did not grant this admission")?;
    grant.replayed = !proposed.freshly_prepared;
    Ok(grant)
}

/// Ensure a committed member configuration, campaign for primary, solicit
/// votes over each configured member's authenticated route, and commit the
/// primary claim when the committed configuration's quorum is satisfied.
///
/// Isolated fallback and unanimous component agreement are distinct from a
/// global quorum. A connected loser remains a follower of the chosen runtime.
pub fn establish_primary(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
) -> Result<Option<FencingToken>> {
    establish_primary_with_model_gate(data_dir, store, cancel, true)
}

pub(crate) fn establish_primary_for_control(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
) -> Result<Option<FencingToken>> {
    establish_primary_with_model_gate(data_dir, store, cancel, false)
}

fn establish_primary_with_model_gate(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
    require_model_candidate: bool,
) -> Result<Option<FencingToken>> {
    let mut node = open_node(data_dir, store)?;
    node.ensure_member_configuration()?;
    if require_model_candidate && node.component_presence()?.candidate.is_none() {
        return Err(PrimaryNotSelected(
            "local runtime has no fresh usable model binding; deterministic recovery remains available".into()
        ).into());
    }
    if let Some(selected) = component_runtime::resume_component(data_dir, store, &mut node, cancel)? {
        return Ok(selected);
    }
    // A stored token is a historical fact, not a fresh quorum. Every startup
    // establishes a new durable primary; each subsequent connected-branch
    // Store admission also needs its own actual control-slot quorum.
    let own = node.local_node_id()?.context("node not initialized")?;
    // Freeze whether this was still the same isolated episode BEFORE this
    // startup advances the term. An old open metadata row may have survived a
    // real quorum takeover and must not erase the next actual Store fork.
    let previous_availability = if node.local_identity()?.is_some() {
        let reservation = Node::open(&data_dir.join("node"))?.reserve_authority()?;
        let previous = reservation.snapshot();
        (previous.is_current_availability() && previous.fence.is_none() && previous.component.is_none())
            .then(|| previous.clone())
    } else {
        None
    };
    let mut contacted = BTreeSet::new();
    // Bound contested recovery. Learning a prefix can require another prepare,
    // but an active competing primary must not cause an endless campaign loop.
    for recovery_round in 0..3 {
        if cancel.is_cancelled() {
            return Err(component_runtime::SelectionCancelled.into());
        }
        let initial_index = node.control_frontier()?.index;
        let config = node
            .member_configuration()?
            .context("missing member configuration")?;
        let caught_up = catch_up_members(
            &mut node,
            &config.voters().into_iter().collect::<Vec<_>>(),
            cancel,
            &mut contacted,
        )?;
        // Do not invalidate a known, authenticated reachable primary merely
        // because this installation was started. Catch-up verifies committed
        // control facts; it does not claim the peer's model is healthy.
        if let Some(fence) = node.fencing_token()?
            && fence.leader_id != own
            && caught_up.iter().any(|outcome| {
                outcome["outcome"] == "synchronized"
                    && outcome["member"] == json!(fence.leader_id)
            })
            && component_runtime::primary_is_resident(&node, &fence, cancel)?
        {
            return Err(PrimaryNotSelected(format!(
                "authenticated primary {} retains term {}",
                fence.leader_id, fence.term
            ))
            .into());
        }
        let mut observed_members = contacted.clone();
        observed_members.insert(own);
        if node.fencing_token()?.is_none() && !contacted.is_empty() && !config.has_quorum(&observed_members) {
            return component_runtime::establish_component(data_dir, store, &mut node, cancel);
        }
        let campaign = node.campaign()?;
        let request = campaign.request.clone();
        let mut outcomes = Vec::new();
        for voter in &campaign.members {
            let Some(peer) = peer_route(&node, *voter)? else {
                outcomes.push(VoteOutcome {
                    voter: *voter,
                    outcome: "no_route".into(),
                    reason: "no registered sync route for this member".into(),
                });
                continue;
            };
            let result: Result<VoteOutcome> = (|| {
                let value = rpc_observed(
                    &peer,
                    &shenko_node::Request::Vote {
                        request: request.clone(),
                    },
                    cancel,
                    &mut contacted,
                )?;
                let response: VoteResponse =
                    serde_json::from_value(value).context("decode vote response")?;
                ensure!(
                    response.responder_id == *voter,
                    "vote response identity differs from the authenticated target route"
                );
                let granted = response.vote_granted;
                let reason = response.reason.clone();
                node.record_vote_response(&request, &response)?;
                node.learn_control_prepare(&response, &mut |request| {
                    rpc_observed(&peer, &request, cancel, &mut contacted)
                })?;
                Ok(VoteOutcome {
                    voter: *voter,
                    outcome: (if granted { "granted" } else { "refused" }).into(),
                    reason,
                })
            })();
            match result {
                Ok(outcome) => outcomes.push(outcome),
                Err(error) => {
                    node.fail_sync_peer(&peer, format!("{error:#}"))?;
                    outcomes.push(VoteOutcome {
                        voter: *voter,
                        outcome: (if contacted.contains(voter) {
                            "responded_unusable"
                        } else {
                            "unreachable"
                        })
                        .into(),
                        reason: format!("{error:#}"),
                    });
                }
            }
        }
        // A recovered old primary/admission may occupy the first slot. Only
        // after learning it may this ballot append its own primary. A recovered
        // configuration changes the quorum and starts a new prepare instead.
        loop {
            let outcome = shenko_store::timing::measure("node.selection.tally", || {
                node.tally_with_checkpoint(campaign.term, || check_selection(cancel))
            })?;
            if outcome.elected {
                replicate_committed_claim(&mut node, cancel)?;
                let fence = node.fencing_token()?;
                if fence
                    .as_ref()
                    .is_some_and(|fence| fence.leader_id == own && fence.term == campaign.term)
                {
                    return Ok(fence);
                }
                return Err(PrimaryNotSelected(
                    "authority changed while announcing the chosen primary".into(),
                )
                .into());
            }
            if node.pending_control_replication()?.is_none() {
                break;
            }
            let committed = replicate_pending_control(&mut node, cancel, &mut contacted)?;
            if !committed.committed {
                break;
            }
            let current = node
                .member_configuration()?
                .context("missing member configuration")?;
            if current.revision != config.revision || current.digest != config.digest {
                break;
            }
        }
        let current_index = node.control_frontier()?.index;
        if current_index > initial_index || node.current_term()? > campaign.term {
            if recovery_round < 2 {
                continue;
            }
            return Err(PrimaryNotSelected(
                "control facts kept changing during bounded primary recovery".into(),
            )
            .into());
        }
        if !contacted.is_empty() {
            // Let a concurrent winner publish phase two, without another
            // campaign that would immediately revoke its term. This is a
            // bounded observation, not a new background follower scheduler.
            let jitter = u64::from(own.0.as_bytes()[15]);
            std::thread::sleep(Duration::from_millis(200 + jitter));
            if cancel.is_cancelled() {
                return Err(component_runtime::SelectionCancelled.into());
            }
            let current = node
                .member_configuration()?
                .context("missing member configuration")?;
            catch_up_members(
                &mut node,
                &current.voters().into_iter().collect::<Vec<_>>(),
                cancel,
                &mut contacted,
            )?;
            if node.fencing_token()?.is_some() {
                return Err(PrimaryNotSelected("a global primary was learned while awaiting component agreement".into()).into());
            }
            return component_runtime::establish_component(data_dir, store, &mut node, cancel);
        }
        if cancel.is_cancelled() {
            return Err(component_runtime::SelectionCancelled.into());
        }
        // Freeze the exact failed round before opening the branch. Both the
        // metadata write and the later Store transaction recheck these facts.
        let reservation = Node::open(&data_dir.join("node"))?.reserve_authority()?;
        let expected = reservation.snapshot().clone();
        if expected.term != campaign.term
            || expected.fence.is_some()
            || expected.configuration.as_ref().is_none_or(|configuration| {
                configuration.revision != request.config_revision
                    || configuration.digest != request.config_digest
            })
        {
            return Err(
                PrimaryNotSelected("authority changed after the isolated campaign".into()).into(),
            );
        }
        drop(reservation);
        // Only an unchanged, previously live isolated episode can continue.
        // Recovered quorum, a learned term, rejoin, missing legacy origin or
        // an orphan metadata fact all require a new actual branch instead.
        let same_episode = match &previous_availability {
            Some(previous) => {
                previous.node_id == expected.node_id
                    && previous.identity == expected.identity
                    && previous.term.checked_add(1) == Some(expected.term)
                    && previous.configuration == expected.configuration
                    && previous.component_revision == expected.component_revision
                    && expected.component.is_none()
                    && serde_json::to_value(&previous.branch)?
                        == serde_json::to_value(&expected.branch)?
            }
            None => false,
        };
        let branch_id = if same_episode {
            expected.identity.branch_id
        } else {
            EntityId::new()
        };
        let reason = format!(
            "election term {} found no authenticated reachable other voter of the committed configuration",
            campaign.term
        );
        tracing::warn!(
            term = campaign.term,
            ?outcomes,
            "isolated election is opening an explicit availability branch"
        );
        node.open_availability_branch_if_current(
            branch_id,
            Some(expected.identity.agent_id),
            &reason,
            &expected,
        )?;
        drop(node);
        crate::runtime_branches::fork_availability_branch(
            data_dir,
            store,
            branch_id,
            &reason,
            &expected.identity,
        )?;
        return Ok(None);
    }
    Err(PrimaryNotSelected("bounded primary recovery exhausted".into()).into())
}

/// Refresh the global control prefix from the configured members.
///
/// The global control prefix is also what a follower needs while it waits for
/// authority: it holds the same durable history, and a stale prefix is not a
/// reason to keep waiting on an old head.
fn catch_up_global_control(
    node: &mut Node,
    cancel: &CancellationToken,
) -> Result<Vec<Value>> {
    let config = node.member_configuration()?
        .context("missing member configuration")?;
    let mut contacted = BTreeSet::new();
    catch_up_members(
        node,
        &config.voters().into_iter().collect::<Vec<_>>(),
        cancel,
        &mut contacted,
    )
}

/// Give voters the committed prefix they need before an election or a
/// membership vote. During recovery this includes old members that voted for
/// a joint transition but never received its committed entry. Divergent
/// prefixes are refused; this cannot replace them. Missing CAS and log values
/// move in bounded chunks/pages, never as a repeatedly growing full history.
fn catch_up_members(
    node: &mut Node,
    members: &[EntityId],
    cancel: &CancellationToken,
    contacted: &mut BTreeSet<EntityId>,
) -> Result<Vec<Value>> {
    let own = node.local_node_id()?;
    let mut outcomes = Vec::with_capacity(members.len());
    for member in members {
        if Some(*member) == own {
            continue;
        }
        let Some(peer) = peer_route(node, *member)? else {
            outcomes.push(json!({
                "member": member,
                "outcome": "no_route",
                "reason": "no registered sync route for this member",
            }));
            continue;
        };
        let result: Result<Value> = (|| {
            let frontier = node.synchronize_control_peer(*member, &mut |request| {
                rpc_observed(&peer, &request, cancel, contacted)
            })?;
            Ok(json!({"member": member, "outcome": "synchronized", "frontier": frontier}))
        })();
        match result {
            Ok(value) => outcomes.push(value),
            Err(error) => {
                node.fail_sync_peer(&peer, format!("{error:#}"))?;
                outcomes.push(json!({
                    "member": member,
                    "outcome": if contacted.contains(member) { "responded_unusable" } else { "unreachable" },
                    "reason": format!("{error:#}"),
                }));
            }
        }
    }
    Ok(outcomes)
}

fn member_change(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
    add: Vec<EntityId>,
    remove: Vec<EntityId>,
) -> Result<Value> {
    ensure!(
        !add.is_empty() || !remove.is_empty(),
        "membership change must add or remove at least one member"
    );
    let mut node = open_node(data_dir, store)?;
    let config = node.ensure_member_configuration()?;
    let requested: BTreeSet<_> = config
        .members
        .iter()
        .chain(add.iter())
        .copied()
        .filter(|id| !remove.contains(id))
        .collect();
    let pending = node.pending_joint_proposal()?;
    let resumed_joint = pending.is_some();
    let resume_catch_up = if let Some(proposal) = &pending {
        ensure!(
            proposal.old_members == config.members
                && config.joint_new.as_ref() == Some(&proposal.new_members)
                && proposal.base_revision.checked_add(1) == Some(config.revision),
            "member configuration changed while reading its pending transition; retry from current facts"
        );
        ensure!(
            requested.iter().copied().collect::<Vec<_>>() == proposal.new_members,
            "membership change conflicts with the pending joint target; finish the existing transition before requesting another target"
        );
        // A voter may have granted the joint ballot without applying its
        // committed entry. Catch up the full old/new union BEFORE campaigning;
        // otherwise the current joint majority cannot recognize this base.
        let voters = config.voters().into_iter().collect::<Vec<_>>();
        catch_up_members(&mut node, &voters, cancel, &mut BTreeSet::new())?
    } else {
        ensure!(
            config.joint_new.is_none(),
            "member configuration changed while reading its pending transition; retry from current facts"
        );
        if requested.iter().copied().collect::<Vec<_>>() == config.members {
            return Ok(json!({"outcome": "already_current", "member_configuration": config}));
        }
        Vec::new()
    };
    ensure!(
        establish_primary_for_control(data_dir, store, cancel)?.is_some(),
        "membership change requires a current primary; local availability work may continue without domain reconfiguration"
    );
    let (proposal, catch_up, joint_votes, joint_outcome) = match pending {
        Some(proposal) => {
            let outcome = node.tally_member_change(&proposal)?;
            (proposal, resume_catch_up, Vec::new(), outcome)
        }
        None => {
            let revision = node
                .member_configuration()?
                .context("no committed member configuration")?
                .revision;
            let joint = node.propose_member_change(MemberChangeRequest {
                operation_id: EntityId::new(),
                expected_revision: revision,
                add,
                remove,
                reason: "operator membership change over authenticated control path".into(),
            })?;
            let catch_up =
                catch_up_members(&mut node, &joint.members, cancel, &mut BTreeSet::new())?;
            let votes = solicit_member_votes(&mut node, &joint, cancel)?;
            let mut outcome = node.tally_member_change(&joint.proposal)?;
            if !outcome.quorum_met && node.pending_control_replication()?.is_some() {
                replicate_pending_control(&mut node, cancel, &mut BTreeSet::new())?;
                outcome = node.tally_member_change(&joint.proposal)?;
            }
            if !outcome.quorum_met {
                bail!(
                    "joint membership change found no quorum; votes={votes:?} reason={}",
                    outcome.reason
                );
            }
            (joint.proposal, catch_up, votes, outcome)
        }
    };
    let voters = proposal
        .old_members
        .iter()
        .chain(proposal.new_members.iter())
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    // Both old and new voters must hold the committed joint configuration
    // before they can approve its final phase.
    let joint_catch_up = catch_up_members(&mut node, &voters, cancel, &mut BTreeSet::new())?;
    ensure!(
        establish_primary_for_control(data_dir, store, cancel)?.is_some(),
        "final membership phase requires durable primary authority under the joint configuration"
    );
    let fin = node.propose_final_member_change(&proposal)?;
    let final_votes = solicit_member_votes(&mut node, &fin, cancel)?;
    let mut final_outcome = node.tally_member_change(&fin.proposal)?;
    if !final_outcome.quorum_met && node.pending_control_replication()?.is_some() {
        replicate_pending_control(&mut node, cancel, &mut BTreeSet::new())?;
        final_outcome = node.tally_member_change(&fin.proposal)?;
    }
    if !final_outcome.quorum_met {
        bail!(
            "final membership change found no quorum; votes={final_votes:?} reason={}",
            final_outcome.reason
        );
    }
    // Inform the old/new union, including removed members, that the final
    // configuration is committed rather than leaving their view joint.
    let final_catch_up = catch_up_members(&mut node, &voters, cancel, &mut BTreeSet::new())?;
    Ok(json!({
        "resumed_joint": resumed_joint,
        "catch_up": catch_up,
        "joint_catch_up": joint_catch_up,
        "final_catch_up": final_catch_up,
        "joint": {"votes": joint_votes, "outcome": joint_outcome},
        "final": {"votes": final_votes, "outcome": final_outcome},
        "member_configuration": node.member_configuration()?,
    }))
}

fn push_member_configuration(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
    peer_id: EntityId,
) -> Result<Value> {
    let mut node = open_node(data_dir, store)?;
    node.member_configuration()?
        .context("no committed member configuration to push")?;
    let peer = peer_route(&node, peer_id)?
        .with_context(|| format!("no registered sync route for peer {peer_id}"))?;
    let frontier =
        node.synchronize_control_peer(peer_id, &mut |request| rpc(&peer, &request, cancel))?;
    Ok(json!({"peer":peer_id,"frontier":frontier}))
}

/// Pull a peer's verified experience over its authenticated route, paging both
/// durable journals.
///
/// The peer's event watermark and the manifest its process actually ran with
/// travel with the experience: a rejoin records what it merged through and
/// whether the peer is a different artifact/OS/arch generation, without
/// adopting the peer's capability facts as this node's own.
fn pull_peer_experience(
    node: &Node,
    peer_id: EntityId,
    cancel: &CancellationToken,
) -> Result<PeerExperience> {
    let peer = peer_route(node, peer_id)?
        .with_context(|| format!("no registered sync route for peer {peer_id}"))?;
    let mut events = Vec::new();
    let mut cursor = "0".to_string();
    let mut events_high_water = "0".to_string();
    loop {
        let value = rpc(
            &peer,
            &shenko_node::Request::Export {
                after: cursor.clone(),
                limit: 128,
            },
            cancel,
        )?;
        let page: Vec<shenko_node::Event> = serde_json::from_value(
            value
                .get("events")
                .context("peer export omitted events")?
                .clone(),
        )?;
        let through = value
            .get("through")
            .and_then(Value::as_str)
            .context("peer export omitted cursor")?
            .to_string();
        events_high_water = through.clone();
        let last = page.last().cloned();
        events.extend(page);
        if through == cursor || last.is_none() {
            break;
        }
        cursor = through;
    }
    let mut receipts = Vec::new();
    let mut cursor = "0".to_string();
    loop {
        let value = rpc(
            &peer,
            &shenko_node::Request::ExportReceipts {
                after: cursor.clone(),
                limit: 128,
            },
            cancel,
        )?;
        let rows: Vec<Value> = serde_json::from_value(
            value
                .get("receipts")
                .context("peer export omitted receipts")?
                .clone(),
        )
        .context("peer receipt page")?;
        let mut page = Vec::with_capacity(rows.len());
        for row in rows {
            page.push(
                serde_json::from_value(
                    row.get("receipt")
                        .context("peer receipt row omitted receipt")
                        .cloned()?,
                )
                .context("peer receipt row")?,
            );
        }
        let through = value
            .get("through")
            .and_then(Value::as_str)
            .context("peer export omitted cursor")?
            .to_string();
        let last = page.last().cloned();
        receipts.extend(page);
        if through == cursor || last.is_none() {
            break;
        }
        cursor = through;
    }
    let peer_identity = rpc(
        &peer,
        &shenko_node::Request::Status { operation_id: None },
        cancel,
    )?;
    let peer_branch: Option<EntityId> = peer_identity
        .pointer("/metadata/identity/branch_id")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("peer branch id")?;
    let peer_manifest: Option<shenko_node::Manifest> = peer_identity
        .get("running_manifest")
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .context("peer running manifest")?;
    // The peer's own Store observation travels with the experience. It is read
    // from the authenticated route and bound to the peer identity it arrived
    // from; when the peer published none, the merge records that it is unknown
    // instead of inventing a fingerprint or a watermark.
    let peer_cognition = peer_cognition_report(peer_id, &peer_identity)?;
    let cognition_fingerprint = peer_cognition.as_ref().map(|fact| fact.fingerprint.clone());
    let cognition_high_water = peer_cognition.as_ref().map(|fact| fact.high_water);
    let cognition_origin = peer_cognition.as_ref().map(CognitionSnapshotReport::origin);
    let note = if cognition_origin.is_some() {
        "experience pulled over authenticated node route; the peer's own Store cognition report travelled with it; conflicts retained as parallel facts"
    } else {
        "experience pulled over authenticated node route; the peer published no cognition observation, so its snapshot generation is unknown; conflicts retained as parallel facts"
    };
    Ok(PeerExperience {
        peer_node_id: peer_id,
        peer_branch_id: peer_branch,
        events,
        receipts,
        cognition_fingerprint,
        cognition_high_water,
        cognition_origin,
        peer_high_water: Some(events_high_water),
        peer_manifest,
        note: note.into(),
    })
}

fn reconcile_with_peer(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
    peer_id: EntityId,
) -> Result<Value> {
    let mut node = open_node(data_dir, store)?;
    // The comparison in the record is between two Store-origin observations, so
    // this installation's own observation is published first. Without it a
    // merge would report `unobserved` for a snapshot this installation can
    // actually read from its Store.
    let cognition = publish_cognition_report(store, &mut node, data_dir);
    if let Err(error) = &cognition {
        tracing::warn!(error=%error, "cognition report not published; the merge records an unknown local snapshot");
    }
    // Nothing is merged by last-write-wins: the node retains conflicts side by
    // side for the subject to judge.
    let experience = pull_peer_experience(&node, peer_id, cancel)?;
    let record = node.reconcile_peer_experience(&experience)?;
    let mut value = json!({"peer": peer_id, "record": record});
    report_cognition_publication(&mut value, &cognition);
    Ok(value)
}

/// Rejoin the domain after a partition.
///
/// The peer's experience is merged first, and only a reconciliation this node
/// really recorded closes the partition branch. The branch is archived with
/// its merge fact instead of being reset, and the reported authority is the
/// committed claim: a rejoin with no committed claim states that it holds no
/// domain-primary authority rather than inventing one.
fn rejoin_with_peer(
    data_dir: &Path,
    store: &Store,
    cancel: &CancellationToken,
    peer_id: EntityId,
    note: &str,
) -> Result<Value> {
    let mut node = open_node(data_dir, store)?;
    // Same producer as reconcile: a rejoin states what this installation holds
    // now, not what a previous tick happened to publish.
    let cognition = publish_cognition_report(store, &mut node, data_dir);
    if let Err(error) = &cognition {
        tracing::warn!(error=%error, "cognition report not published; the merge records an unknown local snapshot");
    }
    let experience = pull_peer_experience(&node, peer_id, cancel)?;
    let record = node.reconcile_peer_experience(&experience)?;
    let mut merged = Vec::new();
    for branch in node.branches()? {
        let unmerged_partition =
            branch.kind == shenko_node::BranchKind::Availability && branch.merged.is_none();
        if !unmerged_partition {
            continue;
        }
        let fact =
            node.merge_availability_branch(branch.branch_id, record.reconciliation_id, note)?;
        merged.push(json!({
            "branch_id": fact.branch_id,
            "merged": fact.merged,
            "retained_experience": fact.retained_experience,
        }));
    }
    let claim = node.committed_primary_claim()?;
    let mut value = json!({
        "peer": peer_id,
        "record": record,
        "merged_branches": merged,
        "committed_primary_claim": claim,
        "this_node_is_primary": node.is_primary()?,
        "globally_claiming_quorum": node.fencing_token()?.is_some(),
        "note": "merged facts are parallel facts; the domain primary is only the committed claim",
    });
    report_cognition_publication(&mut value, &cognition);
    Ok(value)
}

fn confirm(
    store: &Store,
    node: &mut Node,
    peer: &SyncPeer,
    receipt: &Receipt,
    sent: &CognitionReceipt,
    units: &Digest,
) -> Result<()> {
    ensure!(
        receipt.receiver_node_id == peer.node_id && receipt.cognition_ack.peer_id == peer.node_id,
        "replication response is from a different Node"
    );
    ensure!(
        receipt.units_fingerprint == *units
            && receipt.cognition_ack.fingerprint == sent.fingerprint
            && receipt.cognition_ack.high_water == sent.high_water,
        "replication receipt does not match the sent closure"
    );
    ensure!(
        sent.complete && receipt.cognition_ack.verified && receipt.cognition_ack.missing.is_empty(),
        "receiver retained an incomplete or conflicting recovery candidate; not acknowledged"
    );
    ensure!(
        receipt.capabilities.node_id == peer.node_id,
        "receipt capability advertisement names a different Node"
    );
    store.record_cognition_ack(&receipt.cognition_ack)?;
    node.record_peer_capability(
        &receipt.capabilities,
        "verified node-sync receipt bound to this recovery closure",
    )?;
    node.confirm_sync_peer(
        peer,
        &SyncConfirmation {
            cognition_fingerprint: sent.fingerprint.clone(),
            units_fingerprint: units.clone(),
            confirmed_at: chrono::Utc::now(),
        },
    )?;
    Ok(())
}

/// Wall-clock cap for one runtime closure traversal. Production measured
/// single traversals at 385–854 s on a cold 6 GB CAS (2026-12-12, runs
/// 23/24); the default sits above that spread so a normal pass is never cut
/// mid-flight, and well below the unbounded teardown wait it replaces.
/// Override with `SHENKO_REPLICATION_CLOSURE_BUDGET_SECS`.
fn closure_budget() -> Duration {
    const DEFAULT_CLOSURE_BUDGET_SECS: u64 = 1800;
    std::env::var("SHENKO_REPLICATION_CLOSURE_BUDGET_SECS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map(Duration::from_secs)
        .unwrap_or(Duration::from_secs(DEFAULT_CLOSURE_BUDGET_SECS))
}

fn push_all(
    data_dir: &Path,
    store: &Store,
    pass: &ReplicationPass,
) -> Result<Value> {
    let cancel = &pass.cancel;
    let mut node = pass.effect(|| open_node(data_dir, store))?;
    let peers = node.sync_peers()?;
    // The report's fingerprint covers the whole object closure, so producing it
    // re-reads and re-hashes every retained object. Only a peer reads it, and a
    // runtime tick without one would repeat that work forever for nobody: a
    // live installation with no peer and ~2 million objects had one pass open
    // for 22 minutes until the OOM killer ended the process. The stored report stays
    // what it is, an older observation with its own watermark. `sync status`,
    // `sync push`, reconcile and rejoin still observe the Store on demand, and
    // the first tick after `sync enroll` does too.
    if peers.is_empty() && pass.is_runtime_tick() {
        return Ok(json!({"no_peers_unprotected":true,"peers":[],"global_strong_consistency":false,"zero_loss":false}));
    }
    // The runtime replication path bounds every closure traversal: the stop
    // cancellation makes a pass interruptible at object boundaries and the
    // wall-clock budget caps a runaway one. The gate is created per pass but
    // each traversal of it gets a fresh budget window, so one gate serves the
    // whole pass. On-demand CLI sync keeps the historical unbounded behavior.
    let cancelled = || cancel.is_cancelled();
    let owned_gate = pass.budget.map(|budget| {
        shenko_store::roots::ClosureGate::new(Some(&cancelled), Some(budget))
            .with_order_fence(&pass.effect)
    });
    let gate = owned_gate.as_ref();
    // The runtime producer: this is what `shenko start` runs every tick once a
    // peer is enrolled and what `shenko sync push` runs on demand, so the report
    // a peer reads is always one this installation actually computed from its
    // Store.
    // A publication failure is reported, never silently replaced by an older
    // report: a peer then keeps reading the last real observation it has. An
    // unchanged snapshot publishes nothing new (dedup), so a steady tick
    // is a read, not a new revision.
    let cognition = cognition_observation(store, data_dir, gate)
        .and_then(|observation| pass.effect(|| node.publish_cognition_report(&observation)));
    pass.check()?;
    if let Err(error) = &cognition {
        tracing::warn!(error=%error, "cognition report not published; peers keep the last real report");
    }
    if peers.is_empty() {
        let mut status = json!({"no_peers_unprotected":true,"peers":[],"global_strong_consistency":false,"zero_loss":false});
        report_cognition_publication(&mut status, &cognition);
        return Ok(status);
    }
    let transfer = pass.effect(|| {
        stage_declared_recovery_sources(data_dir, store, &node)?;
        header(&mut node)
    });
    let mut results = Vec::with_capacity(peers.len());
    for state in peers {
        if cancel.is_cancelled() {
            break;
        }
        let peer = &state.peer;
        // Independent E1 intake must still run when ordinary task-closure
        // import refuses a parked/live predecessor or package export fails.
        let evidence = pass.effect(|| native_evidence_sync::pull(store, &mut node, peer, cancel));
        pass.check()?;
        let result: Result<Value> = (|| {
            let (header, units) = transfer.as_ref().map_err(|error| anyhow::anyhow!("{error:#}"))?;
            let peer_options = options(data_dir, peer.workspaces.clone());
            // The fingerprint equals the one a full export of the same state
            // would carry, so a confirmed peer costs no export.
            let (fingerprint, _) = store.cognition_fingerprint_with_gate(&peer_options, gate)?;
            if state.confirmation.as_ref().is_some_and(|c| {
                c.cognition_fingerprint == fingerprint && &c.units_fingerprint == units
            }) {
                return Ok(
                    json!({"peer_id":peer.node_id,"outcome":"already_confirmed","confirmation":state.confirmation}),
                );
            }
            let export = store.export_cognition_with_gate(&peer_options, gate)?;
            let (sent, response) = pass.effect(|| {
                exchange(peer, "receive", cancel, |writer| {
                    write_peer_transfer(writer, header, &export, store, peer.node_id, pass)
                })
            })?;
            let received: Receipt =
                serde_json::from_slice(&response).context("decode peer verification receipt")?;
            pass.effect(|| confirm(store, &mut node, peer, &received, &sent, units))?;
            Ok(json!({"peer_id":peer.node_id,"outcome":"verified","receipt":received}))
        })();
        pass.check()?;
        match result {
            Ok(mut value) => {
                value["cognition_outcome"] = value["outcome"].clone();
                match evidence {
                    Ok(report) => {
                        if report.has_debt() {
                            value["native_evidence_debt_retained"] = true.into();
                            value["outcome"] = "unconfirmed".into();
                        }
                        value["native_evidence"] = serde_json::to_value(report)?;
                    }
                    Err(error) => {
                        pass.effect(|| node.fail_sync_peer(peer, format!("native E1: {error:#}")))?;
                        value["outcome"] = "unconfirmed".into();
                        value["native_evidence_error"] = format!("{error:#}").into();
                        value["native_evidence_debt_retained"] = true.into();
                    }
                }
                results.push(value);
            }
            Err(error) => {
                pass.effect(|| node.fail_sync_peer(peer, format!("{error:#}")))?;
                results.push(json!({"peer_id":peer.node_id,"outcome":"unconfirmed","error":format!("{error:#}"),"replication_debt_retained":true,
                    "native_evidence": evidence.as_ref().ok(), "native_evidence_error": evidence.as_ref().err().map(|error| format!("{error:#}"))}));
            }
        }
    }
    let mut status = json!({"no_peers_unprotected":results.is_empty(),"peers":results,"global_strong_consistency":false,"zero_loss":false});
    report_cognition_publication(&mut status, &cognition);
    Ok(status)
}

/// Report what actually happened to this tick's cognition observation: the
/// published report, or the reason none was published. Never a substitute, and
/// never an older report in place of a failed one.
fn report_cognition_publication(status: &mut Value, outcome: &Result<CognitionSnapshotReport>) {
    match outcome {
        Ok(report) => status["cognition_report"] = json!(report),
        Err(error) => status["cognition_report_error"] = json!(format!("{error:#}")),
    }
}

pub async fn run(command: SyncCommand, data_dir: PathBuf) -> Result<()> {
    let store = Arc::new(crate::runtime_bootstrap::open_installation_store(&data_dir)?);
    // Adoption is the divergence-reconciliation entry: it opens the node
    // without the binding gate (a diverged installation must still be able
    // to reach it) and refuses before any write when the adoption would
    // leave the node diverged from the subject binding.
    let mut node = if matches!(command, SyncCommand::Adopt { .. }) {
        open_node_for_adoption(&data_dir, &store)?
    } else {
        open_node(&data_dir, &store)?
    };
    match command {
        SyncCommand::Identity => println!(
            "{}",
            json!({"node_id":node.local_node_id()?,"subject_identity":node.local_identity()?,"roles":node.role_status()?,"capabilities":node.capability_profile()?,"coordination":node.coordination_candidates()?})
        ),
        SyncCommand::Status => {
            // This installation's own status read is also an observation point:
            // the report a peer reads from the node route is whatever this
            // installation last published, so it is produced from the Store
            // here instead of only by the background replication tick. An
            // unchanged Store keeps the published revision (dedup).
            let published = publish_cognition_report(&store, &mut node, &data_dir);
            if let Err(error) = &published {
                tracing::warn!(error=%error, "cognition report not published; the route keeps the last real report");
            }
            let states = node.sync_peers()?;
            if !states.is_empty() {
                stage_declared_recovery_sources(&data_dir, &store, &node)?;
            }
            let (_, units) = header(&mut node)?;
            let mut peers = Vec::new();
            for state in states {
                let cognition = store.cognition_peer_status(
                    state.peer.node_id,
                    &options(&data_dir, state.peer.workspaces.clone()),
                )?;
                let units_confirmed = state
                    .confirmation
                    .as_ref()
                    .is_some_and(|c| c.units_fingerprint == units);
                peers.push(json!({"route":state,"cognition":cognition,"installation_packages_confirmed":units_confirmed,"capability_fact":node.capability_facts()?.into_iter().find(|f| f.node_id == state.peer.node_id),"current_peer_liveness":"not_proven_by_historical_ack"}));
            }
            // The report peers read from this node's route, exactly as it is
            // stored. `null` means this installation published none — a
            // publication failure is reported next to it, never replaced by an
            // older value or a default.
            let mut status = json!({"node_id":node.local_node_id()?,"local_durable":true,"no_peers_unprotected":peers.is_empty(),"peers":peers,"cognition_report":node.cognition_report()?,"capabilities":node.capability_profile()?,"coordination":node.coordination_candidates()?,"workspace_default":"not_replicated","local_credential_stores_and_grants":"not_discovered_or_copied","global_strong_consistency":false,"zero_loss":false});
            let (evidence_debts, evidence_debt_count) = store.native_evidence_delivery_debts()?;
            status["native_evidence_delivery_debts"] = json!({"items":evidence_debts,"total":evidence_debt_count,"limit":64});
            report_cognition_publication(&mut status, &published);
            println!("{status}");
        }
        SyncCommand::Enroll {
            host,
            remote_data_dir,
            remote_binary,
            workspace,
            remote_workspace_root,
        } => {
            let mut peer = SyncPeer {
                node_id: EntityId::new(),
                ssh_target: host,
                remote_binary,
                remote_data_dir,
                workspaces: workspace,
                remote_workspace_root,
            };
            let (_, bytes) = exchange(&peer, "identity", &CancellationToken::new(), |_| Ok(()))?;
            let value: Value = serde_json::from_slice(&bytes)?;
            peer.node_id = serde_json::from_value(
                value
                    .get("node_id")
                    .context("peer omitted actual Node ID")?
                    .clone(),
            )?;
            ensure!(
                Some(peer.node_id) != node.local_node_id()?,
                "peer is this same Node installation"
            );
            // A peer built before capability advertisements exists: accept the
            // missing fact rather than pretend capabilities were observed.
            if let Some(capabilities) = value.get("capabilities") {
                let capabilities: NodeCapabilityProfile =
                    serde_json::from_value(capabilities.clone())?;
                ensure!(
                    capabilities.node_id == peer.node_id,
                    "identity reply capability advertisement names a different Node"
                );
                node.record_peer_capability(
                    &capabilities,
                    "enrollment identity reply over authenticated SSH",
                )?;
            }
            node.register_sync_peer(&peer)?;
            println!(
                "{}",
                json!({"peer":peer,"replicated":false,"next":"shenko sync push; start also reconciles configured peers"})
            );
        }
        SyncCommand::Export { peer_id, workspace } => {
            stage_declared_recovery_sources(&data_dir, &store, &node)?;
            let (header, _) = header(&mut node)?;
            let export = store.export_cognition(&options(&data_dir, workspace))?;
            let receipt = write_transfer(std::io::stdout().lock(), &header, &export)?;
            if let Some(peer) = peer_id {
                store.note_cognition_export(peer, &receipt)?;
            }
        }
        SyncCommand::Receive { workspace_root } => {
            drop(node);
            let receipt = receive(std::io::stdin().lock(), &data_dir, &store, workspace_root)?;
            println!("{}", serde_json::to_string(&receipt)?);
        }
        SyncCommand::Ack => {
            let receipt: Receipt =
                serde_json::from_reader(std::io::stdin().lock().take(1024 * 1024 + 1))?;
            ensure!(
                receipt.receiver_node_id == receipt.cognition_ack.peer_id,
                "ACK Node identity mismatch"
            );
            ensure!(
                receipt.cognition_ack.verified && receipt.cognition_ack.missing.is_empty(),
                "receiver did not verify the complete closure; debt retained"
            );
            store.record_cognition_ack(&receipt.cognition_ack)?;
            let status = store
                .cognition_peer_status(receipt.receiver_node_id, &options(&data_dir, Vec::new()))?;
            ensure!(
                status.acked_fingerprint.as_ref() == Some(&receipt.cognition_ack.fingerprint)
                    && status.acked_high_water == Some(receipt.cognition_ack.high_water),
                "ACK did not match a previously exported closure; debt retained"
            );
            let (_, units) = header(&mut node)?;
            if units == receipt.units_fingerprint {
                if let Some(state) = node
                    .sync_peers()?
                    .into_iter()
                    .find(|p| p.peer.node_id == receipt.receiver_node_id)
                {
                    ensure!(
                        receipt.capabilities.node_id == state.peer.node_id,
                        "ACK capability advertisement names a different Node"
                    );
                    node.record_peer_capability(
                        &receipt.capabilities,
                        "sync ack receipt over authenticated channel",
                    )?;
                    node.confirm_sync_peer(
                        &state.peer,
                        &SyncConfirmation {
                            cognition_fingerprint: receipt.cognition_ack.fingerprint.clone(),
                            units_fingerprint: units,
                            confirmed_at: chrono::Utc::now(),
                        },
                    )?;
                }
            }
            println!("{}", json!({"ack":receipt.cognition_ack}));
        }
        SyncCommand::Sources => {
            stage_declared_recovery_sources(&data_dir, &store, &node)?;
            println!(
                "{}",
                json!({"sources":store.recovery_sources()?,"provider_activated":false})
            );
        }
        SyncCommand::RecoverSource { source_id, output } => {
            let source = store.restore_sqlite_recovery_source(&source_id, &output)?;
            println!(
                "{}",
                json!({"source":source,"output":output,"verified":true,"provider_activated":false})
            );
        }
        SyncCommand::Push => {
            drop(node);
            let value = tokio::task::spawn_blocking(move || {
                push_all(&data_dir, &store, &ReplicationPass::default())
            })
            .await??;
            println!("{value}");
            if value["peers"]
                .as_array()
                .is_some_and(|p| p.iter().any(|v| v["outcome"] == "unconfirmed"))
            {
                bail!("some peers remain unconfirmed; local work and replication debt retained");
            }
        }
        SyncCommand::Evidence { peer } => {
            drop(node);
            let report = tokio::task::spawn_blocking(move || native_evidence_sync::run_once(&data_dir, &store, peer)).await??;
            println!("{}", serde_json::to_value(&report)?);
            if report.has_debt() { bail!("original native E1 facts retained with unresolved delivery gaps or predecessors"); }
            ensure!(report.scanned(), "native E1 scope is not eligible on this authenticated peer");
        }
        SyncCommand::Election { command } => match command {
            ElectionCommand::Status => {
                println!("{}", node.election_status()?);
            }
            ElectionCommand::Campaign => {
                drop(node);
                let fence = tokio::task::spawn_blocking(move || {
                    establish_primary_for_control(&data_dir, &store, &CancellationToken::new())
                })
                .await??;
                match fence {
                    Some(token) => println!(
                        "{}",
                        json!({"elected": true, "fencing_token": token, "availability_branch": false})
                    ),
                    None => println!(
                        "{}",
                        json!({"elected": false, "fencing_token": null, "availability_branch": true})
                    ),
                }
            }
        },
        SyncCommand::Members { command } => match command {
            MembersCommand::Show => {
                println!(
                    "{}",
                    json!({"member_configuration":node.member_configuration()?,"committed_primary_claim":node.committed_primary_claim()?,"branches":node.branches()?})
                );
            }
            MembersCommand::Add { node_ids } => {
                drop(node);
                let value = tokio::task::spawn_blocking(move || {
                    member_change(
                        &data_dir,
                        &store,
                        &CancellationToken::new(),
                        node_ids,
                        Vec::new(),
                    )
                })
                .await??;
                println!("{value}");
            }
            MembersCommand::Remove { node_ids } => {
                drop(node);
                let value = tokio::task::spawn_blocking(move || {
                    member_change(
                        &data_dir,
                        &store,
                        &CancellationToken::new(),
                        Vec::new(),
                        node_ids,
                    )
                })
                .await??;
                println!("{value}");
            }
            MembersCommand::Push { peer } => {
                drop(node);
                let value = tokio::task::spawn_blocking(move || {
                    push_member_configuration(&data_dir, &store, &CancellationToken::new(), peer)
                })
                .await??;
                println!("{value}");
            }
        },
        SyncCommand::Adopt {
            identity_file,
            trusted_node,
            provenance,
            reason,
        } => {
            let trusted_identity: shenko_node::Identity = serde_json::from_reader(
                std::io::BufReader::new(std::fs::File::open(&identity_file).with_context(
                    || format!("read trusted identity {}", identity_file.display()),
                )?),
            )
            .context("decode trusted identity")?;
            ensure_adopt_is_coherent(&store, &trusted_identity, "sync adopt")?;
            let record = node.adopt_identity(AdoptRequest {
                operation_id: EntityId::new(),
                trusted_identity,
                trusted_node_id: trusted_node,
                provenance,
                reason,
            })?;
            println!("{}", serde_json::to_string(&record)?);
        }
        SyncCommand::Reconcile { peer } => {
            drop(node);
            let value = tokio::task::spawn_blocking(move || {
                reconcile_with_peer(&data_dir, &store, &CancellationToken::new(), peer)
            })
            .await??;
            println!("{value}");
        }
        SyncCommand::Rejoin { peer, note } => {
            drop(node);
            let value = tokio::task::spawn_blocking(move || {
                rejoin_with_peer(&data_dir, &store, &CancellationToken::new(), peer, &note)
            })
            .await??;
            println!("{value}");
        }
    }
    Ok(())
}

/// The pause after one replication pass. Passes start at most every 15 s, and
/// a slow pass — a whole verified cognition closure over a large Store on a
/// small host — is followed by at least four times its own duration. This
/// background observer then stays near a fifth of one core instead of running
/// back to back and starving the subject it reports on.
fn replication_pause(elapsed: Duration) -> Duration {
    const PERIOD: Duration = Duration::from_secs(15);
    PERIOD.saturating_sub(elapsed).max(elapsed.saturating_mul(4))
}

/// Record what this runtime actually started. The `Primary` role is recorded
/// only with the committed election's fencing token; `None` records an honest
/// executor/recovery/replica observation with no domain-primary claim —
/// e.g. a deterministic bootstrap or an availability branch after a
/// partition.
pub fn observe(
    data_dir: &Path,
    store: &Store,
    runtime: EntityId,
    fence: Option<&FencingToken>,
) -> Result<()> {
    let mut node = open_node(data_dir, store)?;
    let mut roles = vec![NodeRole::Executor, NodeRole::Recovery, NodeRole::Replica];
    let details = match fence {
        Some(_) => {
            roles.push(NodeRole::Primary);
            "actual subject task and native recovery/replication consumers started as the committed primary; provider readiness remains separate"
        }
        None => {
            "native consumers started without a committed election fence; no domain-primary role claimed"
        }
    };
    node.observe_runtime_roles(
        runtime,
        roles,
        store.get_existing_agent_id()?,
        details.into(),
        fence,
    )?;
    Ok(())
}

/// Record that this runtime is a resident follower.
///
/// A follower holds the installation's durable history and catches up
/// committed control facts. It starts no subject task, no native recovery
/// consumer and no replica worker, and it claims no domain-primary
/// authority. The observation is the queryable fact that tells a resident
/// follower apart from a runtime that never started: it never claims the
/// executor, recovery or replica duties of a selected runtime.
pub fn observe_follower(
    data_dir: &Path,
    store: &Store,
    runtime: EntityId,
    reason: &str,
) -> Result<()> {
    let mut node = open_node(data_dir, store)?;
    node.observe_runtime_roles(
        runtime,
        vec![NodeRole::Follower],
        None,
        format!(
            "resident follower retains durable history and waits for authority: {reason}"
        ),
        None,
    )?;
    Ok(())
}

pub fn node_command(data_dir: &Path) -> Result<()> {
    let store = crate::runtime_bootstrap::open_installation_store(data_dir)?;
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(shenko_node::MAX_NODE_REQUEST as u64 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= shenko_node::MAX_NODE_REQUEST,
        "Node request exceeds 16MiB"
    );
    let request = serde_json::from_slice(&bytes)?;
    // The same contract the CLI enforces: identity-writing requests are
    // refused before the node records anything it cannot keep coherent with
    // the store's subject binding. `adopt` is the divergence-recovery op and
    // reaches the node even when the pair already diverged; `join` can only
    // ever write the bound identity and is rejected outright when it tries
    // to adopt a different self.
    match &request {
        shenko_node::Request::Adopt { request: adopt } => {
            ensure_adopt_is_coherent(&store, &adopt.trusted_identity, "sync adopt")?;
        }
        shenko_node::Request::Join { identity, .. } => {
            ensure_adopt_is_coherent(&store, identity, "node join")?;
        }
        _ => {}
    }
    let mut node = match &request {
        shenko_node::Request::Adopt { .. } => open_node_for_adoption(data_dir, &store)?,
        _ => open_node(data_dir, &store)?,
    };
    let value = match request {
        shenko_node::Request::NativeEvidencePage { subject_id, origin_proof, scope, cursor, page_items } =>
            serde_json::to_value(native_evidence_sync::serve(&store, &mut node, subject_id, &origin_proof, &scope, cursor.as_ref(), page_items)?)?,
        shenko_node::Request::ComponentObserve => serde_json::to_value(component_runtime::observe_component(&mut node, &CancellationToken::new())?)?,
        shenko_node::Request::PrepareComponent { proposal } => {
            let observed = component_runtime::observe_component(&mut node, &CancellationToken::new())?;
            serde_json::to_value(node.prepare_component(&proposal, &observed)?)?
        }
        request => node.handle(request)?,
    };
    println!("{value}");
    Ok(())
}

#[cfg(test)]
mod pacing_tests {
    use super::*;

    #[test]
    fn slow_replication_passes_never_run_back_to_back() {
        // A fast pass keeps the 15 s start-to-start cadence.
        assert_eq!(replication_pause(Duration::from_secs(1)), Duration::from_secs(14));
        // A minute-long closure scan yields four idle minutes, not another scan.
        assert_eq!(replication_pause(Duration::from_secs(60)), Duration::from_secs(240));
    }
}
