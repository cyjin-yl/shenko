//! `wasi.exec` — run an installed named WASI tool through the real WasmRuntime.
//!
//! The host process performs I/O plumbing and ledger bookkeeping; the actual
//! tool logic executes inside the WASM module, which is the honest execution
//! boundary required (an H-level host relay never counts).
//! Uninstalled or unresolved named targets produce an explicit
//! `TOOL_UNSUPPORTED`/`TOOL_UNAVAILABLE` result rather than a silent miss.
use anyhow::{Result, ensure};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD as B64};
use serde::{Deserialize, Serialize};
use shenko_node::Node;
use shenko_store::Store;
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_types::{
    commit::CommitRef,
    effect::{
        CancelContract, CheckpointContract, EffectActionKind, EffectContract,
        EffectContractBuilder, ExternalEffect, GuaranteeBasis, IdempotencyGuarantee,
        LifecycleContract, ResourceAccess,
    },
    evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
    ids::*,
    object::*,
    operation::*,
    plugin_runtime::NativeCapabilityDeclaration,
    task::*,
};
use shenko_wasm::{
    InputFile, MountMode, MountSpec, OutputFile, WasiCancellation, WasiCommand, WasiRunControl, WasiRunOutcome,
    ToolMountProfile, WasmRuntime, resolve_tool, tool_module,
};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read, Seek, SeekFrom},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

const MAX_ARG_BYTES: usize = 4096;
const MAX_ARGS: usize = 64;
const MAX_ENV: usize = 64;
const MAX_STDIN_BYTES: usize = 64 * 1024;
/// The normalized result must fit the native settlement limit
/// (`shenko-store` reads normalized objects under a 512 KiB cap). Inline
/// previews allow worst-case JSON escaping (six bytes per input byte).
const MAX_STREAM_PREVIEW_BYTES: usize = 16 * 1024;
const MAX_TIMEOUT_SECS: u64 = 300;
const CONTRACT: &[u8] =
    b"shenko.wasi.exec/v2: execute digest-verified WASI preview1 bytes under the actual frozen \
      mount closure and explicit managed_home/read_only profile, admit the package's declared \
      capability requirements against that exact grant and refuse the run when they are unmet, \
      bind the receipt to the environment generation's locked closure, preserve cancellation and \
      deadline outcomes, freeze explicit network grants before T1 and open their sockets only \
      after arming, and retain unknown file or network effects without replay or false settlement";

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct WasiExecInput {
    /// Tool name, or name@version when several versions are installed.
    tool: String,
    /// Explicit capability profile. The default keeps the managed home's
    /// declared permissions; read_only actually withdraws write capabilities.
    #[serde(default)]
    mount_profile: ToolMountProfile,
    /// Arguments after argv[0]; argv[0] is the installed tool's entry name.
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    /// Exact transport reach for this invocation, independent of the package's
    /// requirements. An empty grant provides no sockets.
    #[serde(default)]
    network: Vec<shenko_node::NetworkTarget>,
    /// Base64 stdin bytes; omitted means an empty stream.
    #[serde(default)]
    stdin_b64: Option<String>,
    /// Guest execution deadline (C05 `WasiRunControl::deadline`): the guest
    /// is interrupted at a wasmtime epoch checkpoint after this budget. A
    /// guest blocked inside a blocking host call can outlive it — the
    /// deadline bounds guest-executed work, never claims it stopped early.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// Resolution refused the tool before any arming — an explicit, recorded
/// answer for the model. Distinct from genuine store/IO faults which are
/// handler errors worth parking for.
#[derive(Debug)]
pub(crate) enum PrepareError {
    Refusal(String),
    Fault(anyhow::Error),
}

#[derive(Debug, Serialize)]
struct FrozenInput {
    tool: String,
    mount_profile: ToolMountProfile,
    mounts: Vec<MountSpec>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    network: Vec<shenko_node::NetworkTarget>,
    stdin_len: usize,
    stdin_digest: Digest,
    timeout_secs: u64,
    resolved_tool: ResolvedTool,
}

/// The exact artifact identity the operation bound to, sealed into the
/// operation's final input so a later registry change cannot rewrite what ran.
#[derive(Debug, Clone, Serialize)]
struct ResolvedTool {
    name: String,
    version: String,
    abi: String,
    digest: Digest,
    bytes: u64,
    entrypoint: String,
    imports: Vec<String>,
    /// The environment generation that pinned this version. `None` means the
    /// invocation resolved a version outside the active closure (explicit
    /// name@version) or the installation had no generation yet; either way the
    /// receipt says exactly which closure ran.
    environment: Option<shenko_wasm::ToolEnvironment>,
    /// The capability requirements that were admitted for this run. This is the
    /// declaration the environment generation froze when it pins this version,
    /// otherwise the one the retained unit version authored; an old package
    /// stays `unrecorded`.
    capabilities: shenko_node::PackageDeclaration,
    /// The locked closure member this run executed under, read from the
    /// generation document: its frozen edges and declarations are the
    /// dependency meaning of the run, not whatever the live unit row says now.
    locked: Option<shenko_node::EnvironmentMember>,
}

/// Bounded evidence of one guest stream: full size + full digest computed by
/// streaming the file, plus a bounded head preview (the only bytes ever
/// resident in memory).
#[derive(Debug, Clone)]
struct StreamEvidence {
    object: ObjectRef,
    preview: Vec<u8>,
    truncated: bool,
}

/// Raw guest observation produced on the execution thread.
#[derive(Debug)]
struct GuestRun {
    outcome: Option<WasiRunOutcome>,
    exit_code: Option<i32>,
    stdout: Option<StreamEvidence>,
    stderr: Option<StreamEvidence>,
    transport_error: Option<String>,
}

#[derive(Debug, Serialize)]
struct StreamReport {
    object: ObjectRef,
    /// Base64 head of the stream, capped at MAX_STREAM_PREVIEW_BYTES.
    preview_b64: String,
    preview_bytes: u64,
    truncated: bool,
}

impl StreamReport {
    fn from_evidence(evidence: &StreamEvidence) -> Self {
        Self {
            object: evidence.object.clone(),
            preview_b64: B64.encode(&evidence.preview),
            preview_bytes: evidence.preview.len() as u64,
            truncated: evidence.truncated,
        }
    }
}

#[derive(Debug, Serialize)]
struct WasiObservation {
    operation_id: EntityId,
    tool: ResolvedTool,
    mount_profile: ToolMountProfile,
    outcome: Option<String>,
    exit_code: Option<i32>,
    stdout: Option<StreamReport>,
    stderr: Option<StreamReport>,
    transport_error: Option<String>,
}

#[derive(Debug, Serialize)]
struct WasiExecResult {
    tool: String,
    mount_profile: ToolMountProfile,
    version: String,
    digest: String,
    /// The environment generation the run resolved through, if any.
    environment: Option<shenko_wasm::ToolEnvironment>,
    /// The admitted capability declaration, or `unrecorded`.
    capabilities: shenko_node::PackageDeclaration,
    outcome: Option<String>,
    exit_code: Option<i32>,
    stdout_utf8: Option<String>,
    stderr_utf8: Option<String>,
    stdout_bytes: Option<u64>,
    stderr_bytes: Option<u64>,
    stdout_ref: Option<ObjectRef>,
    stderr_ref: Option<ObjectRef>,
    truncated: bool,
    /// Explicit TOOL_* / WASI_* reason when resolution or the guest failed.
    error: Option<String>,
}

/// Runs installed WASI preview1 tools against the managed home/mount closure.
/// Constructed with the same mounts the home manifest declares; the tool
/// inventory is reopened per execution so newly installed tools are visible,
/// every resolution binds this installation's own unit records and every
/// artifact digest is re-verified before it runs.
pub struct WasiExecHandler {
    store: Arc<Store>,
    mounts: Vec<MountSpec>,
    data_dir: PathBuf,
}

impl WasiExecHandler {
    pub fn new(store: Arc<Store>, mounts: Vec<MountSpec>, data_dir: PathBuf) -> Self {
        Self {
            store,
            mounts,
            data_dir,
        }
    }

    fn plugin_id() -> EntityId {
        "19c7bf88-f365-468d-ae79-92f60021ceb5"
            .parse()
            .expect("fixed built-in plugin UUID")
    }

    fn seal<T: Serialize>(&self, value: &T, schema: &str) -> Result<ObjectRef> {
        match self.store.cas.seal_object(
            &serde_json::to_vec(value)?,
            "application/json",
            "wasi-exec-effects",
            schema,
            2,
        ) {
            Ok(sealed) => Ok(sealed.object),
            Err(error) => {
                self.store.close_external_writer();
                Err(error.into())
            }
        }
    }

    /// Whether a plain tool name resolves in this installation's inventory.
    pub(crate) fn selects(&self, tool: &str) -> bool {
        Node::open_inspect(&self.data_dir.join("node"))
            .ok()
            .flatten()
            .and_then(|node| node.tool_unit_facts().ok())
            .is_some_and(|facts| resolve_tool(&facts, tool).is_ok())
    }

    /// Find an installed tool in this installation's own inventory.
    pub(crate) fn open_tool(
        &self,
        tool: &str,
        generation: &RuntimeGeneration,
    ) -> std::result::Result<(Node, shenko_wasm::ToolRecord), PrepareError> {
        // Resolution errors are explicit and recorded as the task's result,
        // never a silent fallback to a host binary. Resolution reads only
        // this installation's own node inventory — a dropped foreign tools/
        // directory has no effect because the records are unit facts. A
        // missing inventory resolves against zero installed tools, which
        // still produces the honest TOOL_UNSUPPORTED/TOOL_UNAVAILABLE answers.
        let node = Node::open_inspect(&self.data_dir.join("node")).map_err(PrepareError::Fault)?;
        let facts = match &node {
            Some(node) => node.tool_unit_facts().map_err(PrepareError::Fault)?,
            None => Vec::new(),
        };
        let (record, _) = resolve_tool(&facts, tool)
            .map_err(|error| PrepareError::Refusal(error.to_string()))?;
        let node = node.ok_or_else(|| {
            PrepareError::Fault(anyhow::anyhow!(
                "no node installation at {}/node; run `shenko start` once",
                self.data_dir.display()
            ))
        })?;
        // Installation binding: the node must belong to this subject, the same
        // check node_sync::open_node enforces on the writable path. A
        // transplanted sibling installation's node/ cannot lend its tool
        // records into this home's mounts.
        let expected = self.expected_node_identity().map_err(PrepareError::Fault)?;
        let actual = node.local_identity().map_err(PrepareError::Fault)?;
        if actual != expected {
            return Err(PrepareError::Refusal(
                "INSTALLATION_IDENTITY_MISMATCH: node identity does not match \
                 this installation's subject binding; reconcile before exec"
                    .into(),
            ));
        }
        // Durable plugin-root lifecycle admission: if this tool version is
        // governed by a durable PluginRootRecord, only an Attached installation
        // in the current runtime generation may admit new calls. Retired or
        // unattached plugins are refused loudly while keeping historical
        // receipts readable.
        self.enforce_plugin_root_lifecycle(&record, generation)?;
        Ok((node, record))
    }

    /// Read and verify an installed tool's module bytes.
    pub(crate) fn tool_bytes(
        &self,
        node: &Node,
        record: &shenko_wasm::ToolRecord,
    ) -> std::result::Result<(Vec<u8>, shenko_wasm::ModuleInspection), PrepareError> {
        match record.artifact.kind {
            shenko_wasm::ToolArtifactKind::NodeInline => {
                tool_module(node, record).map_err(PrepareError::Fault)
            }
            shenko_wasm::ToolArtifactKind::ContentStore => {
                let content = shenko_wasm::CasToolContentStore::new(&self.store.cas);
                shenko_wasm::tool_module_with_store(node, record, &content)
                    .map_err(PrepareError::Fault)
            }
        }
    }

    /// Validate the invocation input, resolve the tool record and return the
    /// frozen input plus the module bytes. Resolution failures are `Refusal`
    /// (recorded as the task's explicit result); store/IO faults are `Fault`.
    fn prepare(
        &self,
        invocation: &NativeTaskInvocation,
    ) -> std::result::Result<(FrozenInput, Vec<u8>, Vec<u8>), PrepareError> {
        let parsed = (|| -> Result<(WasiExecInput, Vec<u8>)> {
            let input: WasiExecInput = serde_json::from_value(invocation.input.clone())?;
            ensure!(!input.tool.is_empty(), "wasi.exec input requires `tool`");
            ensure!(input.args.len() <= MAX_ARGS, "wasi.exec args exceed {MAX_ARGS}");
            for arg in &input.args {
                ensure!(
                    arg.len() <= MAX_ARG_BYTES,
                    "wasi.exec arg exceeds {MAX_ARG_BYTES} bytes"
                );
            }
            ensure!(
                input.env.len() <= MAX_ENV,
                "wasi.exec env exceeds {MAX_ENV} entries"
            );
            let stdin = match &input.stdin_b64 {
                Some(b64) => B64.decode(b64).map_err(|e| anyhow::anyhow!("stdin_b64: {e}"))?,
                None => Vec::new(),
            };
            ensure!(
                stdin.len() <= MAX_STDIN_BYTES,
                "wasi.exec stdin exceeds {MAX_STDIN_BYTES}"
            );
            let timeout_secs = input.timeout_secs.unwrap_or(60);
            ensure!(
                (1..=MAX_TIMEOUT_SECS).contains(&timeout_secs),
                "timeout must be 1..={MAX_TIMEOUT_SECS} seconds"
            );
            Ok((input, stdin))
        })();
        let (input, stdin) = parsed.map_err(PrepareError::Fault)?;

        let (node, record) =
            self.open_tool(&input.tool, &invocation.task_invocation.software_generation)?;
        // The frozen mount closure this run will actually hand the guest.
        let mounts = input.mount_profile.resolve(&self.mounts);
        // A package's declared requirements are admitted against that real
        // grant plus the explicit environment — never against its own claims.
        // An unrecorded declaration produces no problems: the run keeps exactly
        // the profile's grant.
        // Validation is pure. DNS and connection attempts occur only in the
        // runtime, after arm_external_operation durably records T1.
        shenko_wasm::NetworkAdmission::from_granted_targets(&input.network)
            .map_err(|error| PrepareError::Refusal(error.to_string()))?;
        let mut granted = shenko_wasm::GrantedCapabilities::of_invocation(&mounts, &input.env);
        if !input.network.is_empty() {
            granted = granted.with_network(input.network.clone());
        }
        let unmet = shenko_wasm::capability_problems(&record.capabilities, &granted);
        if !unmet.is_empty() {
            return Err(PrepareError::Refusal(unmet.join("; ")));
        }
        // The locked closure member the environment pin names. Its frozen
        // edges and declarations are the authority for what this run depends
        // on, so they are read from the generation document and sealed into the
        // input instead of being re-derived from mutable unit rows.
        let locked = match &record.environment {
            Some(pin) => node
                .environment_members(pin.generation)
                .map_err(PrepareError::Fault)?
                .into_iter()
                .find(|member| {
                    member.unit_id == record.unit_id && member.revision == record.version
                }),
            None => None,
        };
        // Re-verify the exact artifact bytes against the retained digest on
        // every execution: the materialized copy is never trusted.
        // tool_module returns the *actual* inspection — its imports are what
        // the sealed execution record reports, not the authored descriptor.
        //
        // Both storage classes this installer produces are executable: an
        // inline artifact is the unit's own object, and an out-of-line artifact
        // is reassembled from its verified chunk objects in the installation's
        // content store. Neither path is trusted before this re-verification.
        let (bytes, inspection) = self.tool_bytes(&node, &record)?;
        let resolved_tool = ResolvedTool {
            name: record.name,
            version: record.version,
            abi: record.abi.name().into(),
            digest: record.digest,
            bytes: bytes.len() as u64,
            entrypoint: record.entrypoint,
            imports: inspection.imports,
            environment: record.environment,
            capabilities: record.capabilities,
            locked,
        };
        let frozen = FrozenInput {
            tool: input.tool,
            mount_profile: input.mount_profile,
            mounts,
            args: input.args,
            env: input.env,
            network: input.network,
            stdin_len: stdin.len(),
            stdin_digest: Digest::blake3(&stdin),
            timeout_secs: input.timeout_secs.unwrap_or(60),
            resolved_tool,
        };
        Ok((frozen, bytes, stdin))
    }

    /// The subject-derived identity this installation's node must carry — the
    /// exact derivation `node_sync::open_node` uses for Initialize/Join.
    ///
    /// Resolves `<data_dir>/current-slot` when present so post-A/B-update
    /// installations inspect the live version slot's `shenko.db` rather than a
    /// retired root-level database.
    fn expected_node_identity(&self) -> Result<Option<shenko_node::Identity>> {
        let live = self.store.installation_binding()?;
        let active_db = resolve_live_slot_db(&self.data_dir)?;
        let current = Store::inspect_installation_binding(&active_db)?;
        ensure!(live == current,
            "INSTALLATION_IDENTITY_MISMATCH: managed home database no longer matches the live Store");
        Ok(live.subject.map(|subject| shenko_node::Identity {
            agent_id: subject.agent_id,
            branch_id: subject.branch_id,
            origin_proof: subject.origin_proof,
        }))
    }

    fn enforce_plugin_root_lifecycle(
        &self,
        record: &shenko_wasm::ToolRecord,
        runtime_generation: &RuntimeGeneration,
    ) -> std::result::Result<(), PrepareError> {
        let records = self
            .store
            .plugin_root_records(None, 256)
            .map_err(|error| PrepareError::Fault(anyhow::anyhow!("{error}")))?;
        let matching: Vec<_> = records
            .into_iter()
            .filter(|entry| {
                entry.identity.unit_id == record.unit_id
                    && entry.identity.unit_revision == record.version
                    && entry.identity.implementation.artifact.digest == record.digest
            })
            .collect();
        if matching.is_empty() {
            return Ok(());
        }
        if matching
            .iter()
            .any(|entry| entry.admits_new_calls(runtime_generation))
        {
            return Ok(());
        }
        let latest = &matching[0];
        let refusal = match latest.phase {
            shenko_types::plugin_runtime::PluginRootPhase::Retired => format!(
                "TOOL_RETIRED:{}@{}: plugin installation {} is retired and admits no new calls",
                record.name, record.version, latest.installation_id
            ),
            shenko_types::plugin_runtime::PluginRootPhase::Attached => format!(
                "TOOL_GENERATION_MISMATCH:{}@{}: plugin installation {} is attached to {:?}, not runtime generation {}",
                record.name,
                record.version,
                latest.installation_id,
                latest.attached_runtime_generation,
                runtime_generation.0
            ),
            phase => format!(
                "TOOL_NOT_ATTACHED:{}@{}: plugin installation {} is in phase {} (expected attached)",
                record.name,
                record.version,
                latest.installation_id,
                phase.name()
            ),
        };
        Err(PrepareError::Refusal(refusal))
    }

    /// Retain every byte in CAS by streaming, plus a bounded text preview.
    fn stream_evidence(store: &Store, path: &PathBuf) -> Result<StreamEvidence> {
        let mut file = fs::File::open(path)?;
        let sealed = match store.cas.seal_reader(
            &mut file, "application/octet-stream", "wasi-exec-streams", "wasi-stream", 1,
        ) {
            Ok(sealed) => sealed,
            Err(error) => {
                store.close_external_writer();
                return Err(error.into());
            }
        };
        file.seek(SeekFrom::Start(0))?;
        let mut preview = Vec::new();
        file.take(MAX_STREAM_PREVIEW_BYTES as u64).read_to_end(&mut preview)?;
        Ok(StreamEvidence {
            truncated: sealed.object.bytes > preview.len() as u64,
            object: sealed.object,
            preview,
        })
    }

    /// The blocking WASI execution itself: temp files carry the streams so a
    /// bounded, streaming read-back reports exact sizes and digests without
    /// ever loading a full stream. The deadline is the real C05 guest control:
    /// `run_wasi_module` returns `WasiRunOutcome::DeadlineExceeded` after
    /// interrupting the guest at an epoch checkpoint, so this worker finishes
    /// and is always joined by the caller — no detached guest ownership.
    fn execute_blocking(
        store: Arc<Store>,
        bytes: Vec<u8>,
        frozen: FrozenInput,
        stdin: Vec<u8>,
        io_dir: PathBuf,
        cancel: WasiCancellation,
    ) -> Result<GuestRun> {
        let stdin_path = io_dir.join("stdin.bin");
        let stdout_path = io_dir.join("stdout.bin");
        let stderr_path = io_dir.join("stderr.bin");
        let run = (|| -> Result<WasiRunOutcome> {
            fs::write(&stdin_path, &stdin)?;
            let stdout_file = fs::File::create(&stdout_path)?;
            let stderr_file = fs::File::create(&stderr_path)?;
            let mut command = WasiCommand::new(
                InputFile::new(fs::File::open(&stdin_path)?),
                OutputFile::new(stdout_file),
                OutputFile::new(stderr_file),
            );
            let mut arguments = Vec::with_capacity(frozen.args.len() + 1);
            arguments.push(frozen.resolved_tool.name.clone());
            arguments.extend(frozen.args.iter().cloned());
            command.arguments = arguments;
            command.environment = frozen
                .env
                .iter()
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect();
            command.network = shenko_wasm::NetworkAdmission::from_granted_targets(&frozen.network)?;
            command.control = WasiRunControl {
                deadline: Some(Duration::from_secs(frozen.timeout_secs)),
                cancel: Some(cancel),
                // This path does not request live write withdrawal; the run
                // keeps its declared mount permissions for its whole life.
                revocation: None,
            };
            let mut runtime = WasmRuntime::with_mounts(frozen.mounts)?;
            runtime.run_wasi_module(&bytes, command)
        })();
        let stdout = Some(Self::stream_evidence(&store, &stdout_path)?);
        let stderr = Some(Self::stream_evidence(&store, &stderr_path)?);
        let (outcome, exit_code, transport_error) = match run {
            Ok(outcome) => {
                let exit_code = match outcome {
                    WasiRunOutcome::Exited(code) => Some(code),
                    _ => None,
                };
                (Some(outcome), exit_code, None)
            }
            Err(error) => (None, None, Some(error.to_string())),
        };
        Ok(GuestRun {
            outcome,
            exit_code,
            stdout,
            stderr,
            transport_error,
        })
    }

    fn new_operation(
        &self,
        invocation: &NativeTaskInvocation,
        input_ref: ObjectRef,
        resource: ObjectRef,
        acceptance: ObjectRef,
        retry: ObjectRef,
        version: &VersionRef,
    ) -> Result<(OperationRecord, AttemptRecord)> {
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let contract_digest = Digest::blake3(CONTRACT);
        let operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: invocation.task_invocation.task_id,
            logical_key: "native-handler".into(),
            operation_name: "wasi.exec.v2".into(),
            input_schema_version: 2,
            output_schema_version: 2,
            final_input_ref: input_ref.clone(),
            input_digest: input_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                contract_digest,
                receipt_reader_ref: version.clone(),
            },
            resource_bindings_ref: resource,
            authority_ref: invocation.authority.clone(),
            acceptance_predicate_ref: acceptance,
            retry_contract_ref: retry,
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: zero,
            evidence_through: None,
        };
        let attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id: EntityId::new(),
            operation_id: invocation.operation_id,
            attempt_no: 1,
            invocation_id: invocation.task_invocation.invocation_id,
            worker_id: invocation.task_invocation.worker_id,
            node_id: invocation.task_invocation.node_id,
            epoch: invocation.task_invocation.epoch,
            implementation_ref: version.clone(),
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: zero,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: None,
            started_at: None,
            last_observed_at: None,
            final_receipt_id: None,
        };
        Ok((operation, attempt))
    }

    fn version_ref() -> Result<VersionRef> {
        Ok(VersionRef {
            artifact: ArtifactRef {
                digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                locator: "builtin:wasi-exec-v2".into(),
            },
            symbol: "wasi.exec.execute".into(),
            schema: SchemaRef {
                name: "wasi-exec-observation-v2".into(),
                major: 2,
                digest: shenko_kernel::native_artifact::native_schema_digest("wasi-exec-observation-v2", 2),
            },
        })
    }

    async fn run(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let (frozen, bytes, stdin) = match self.prepare(&invocation) {
            Ok(parts) => parts,
            Err(PrepareError::Refusal(detail)) => {
                return self.resolve_failure(invocation, detail).await;
            }
            Err(PrepareError::Fault(error)) => return Err(error),
        };
        let resolved_tool = frozen.resolved_tool.clone();
        let mount_profile = frozen.mount_profile;
        let no_writable_reach = frozen.network.is_empty()
            && frozen.mounts.iter().all(|mount| mount.mode == MountMode::ReadOnly);

        let input_ref = self.seal(&frozen, "wasi-exec-frozen-input")?;
        let bindings = ResourceBindings {
            provider: "wasi.exec.v2".into(),
            account_identity: String::new(),
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: "managed_home_mounts_and_admitted_capabilities".into(),
            extra: serde_json::json!({
                "tool": resolved_tool.name,
                "version": resolved_tool.version,
                "artifact_digest": resolved_tool.digest,
                "abi": resolved_tool.abi,
                "environment": resolved_tool.environment,
                "declared_capabilities": resolved_tool.capabilities,
                "mount_profile": mount_profile,
                "mounts": frozen.mounts,
                "network": frozen.network,
            }),
        };
        let resource = self.seal(&bindings, "wasi-exec-binding")?;
        let acceptance = self.seal(
            &"guest returned an exit code under the declared mounts; \
              resolution refusals carry an explicit TOOL_* reason",
            "wasi-exec-acceptance",
        )?;
        let retry = self.seal(
            &"an armed guest run without evidence remains unknown; no automatic replay",
            "wasi-exec-retry",
        )?;
        let version = Self::version_ref()?;
        let (mut operation, mut attempt) = self.new_operation(
            &invocation,
            input_ref,
            resource,
            acceptance,
            retry,
            &version,
        )?;
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }

        // T1 commit precedes guest execution, like host.printf. The guest runs
        // on its own thread inside the real WasmRuntime under the real C05
        // deadline control; the worker therefore always finishes and is
        // always joined — ownership of a finished guest is never abandoned
        // and the stream directory is removed only after the join.
        let io_dir = std::env::temp_dir().join(format!("shenko-wasi-io-{}", EntityId::new()));
        fs::create_dir_all(&io_dir)?;
        let stream_store = Arc::clone(&self.store);
        let io_dir_run = io_dir.clone();
        // C05's interruptible token: durable abort_request propagates into the
        // running guest's epoch checkpoints; the worker is still always
        // joined before the io dir is removed.
        let cancel = WasiCancellation::default();
        // Process/runtime panic or an incorrectly dropped caller still
        // signals the real guest. Ordinary lifecycle teardown additionally
        // awaits this handler and therefore joins the guest before returning.
        struct CancelGuestOnDrop(WasiCancellation);
        impl Drop for CancelGuestOnDrop {
            fn drop(&mut self) { self.0.cancel(); }
        }
        let _cancel_on_drop = CancelGuestOnDrop(cancel.clone());
        if invocation.cancellation.is_cancelled() { cancel.cancel(); }
        let worker_cancel = cancel.clone();
        let blocking = tokio::task::spawn_blocking(move || {
            Self::execute_blocking(stream_store, bytes, frozen, stdin, io_dir_run, worker_cancel)
        });
        let mut cancellation_read_error = None;
        let join_result = {
            // The guest's completion wakes this loop directly; caller
            // cancellation and the durable abort_request are checked every
            // 100 ms, the same cadence as an MCP tool call.
            tokio::pin!(blocking);
            loop {
                if let Ok(joined) = tokio::time::timeout(Duration::from_millis(100), &mut blocking).await {
                    break joined;
                }
                if cancel.is_cancelled() {
                    continue;
                }
                if invocation.cancellation.is_cancelled() {
                    cancel.cancel();
                    continue;
                }
                // Poll the durable task record: a committed abort_request
                // reaches the guest through the cancellation token.
                match self.store.external_task(invocation.task.task_id) {
                    Ok(task) if task.abort_request.is_some() => cancel.cancel(),
                    Ok(_) => {}
                    Err(error) => {
                        // Loss of durable cancellation authority must not be
                        // silently treated as permission to keep running.
                        // Request a stop, join, then preserve this primary
                        // error; the armed operation remains unreplayed.
                        cancellation_read_error = Some(error);
                        cancel.cancel();
                        break (&mut blocking).await;
                    }
                }
            }
        };
        if let Some(error) = cancellation_read_error {
            return Err(error);
        }
        let guest = match join_result {
            Ok(Ok(guest)) => Some(guest),
            Ok(Err(error)) => return Err(error),
            Err(join) => Some(GuestRun {
                outcome: None,
                exit_code: None,
                stdout: None,
                stderr: None,
                transport_error: Some(format!("guest thread failed: {join}")),
            }),
        };
        let _ = fs::remove_dir_all(&io_dir);

        let outcome = guest.as_ref().and_then(|guest| guest.outcome).map(|outcome| match outcome {
            WasiRunOutcome::Exited(0) => OperationOutcome::Succeeded,
            WasiRunOutcome::Exited(_) => OperationOutcome::Failed,
            WasiRunOutcome::Cancelled => OperationOutcome::Cancelled,
            WasiRunOutcome::DeadlineExceeded => OperationOutcome::Interrupted,
        });
        let normalized = self.seal(
            &WasiExecResult {
                tool: resolved_tool.name.clone(),
                mount_profile,
                version: resolved_tool.version.clone(),
                digest: resolved_tool.digest.to_string(),
                environment: resolved_tool.environment.clone(),
                capabilities: resolved_tool.capabilities.clone(),
                outcome: guest.as_ref().and_then(|o| o.outcome.map(|v| format!("{v:?}"))),
                exit_code: guest.as_ref().and_then(|o| o.exit_code),
                stdout_utf8: guest.as_ref().and_then(|o| o.stdout.as_ref())
                    .map(|s| String::from_utf8_lossy(&s.preview).into_owned()),
                stderr_utf8: guest.as_ref().and_then(|o| o.stderr.as_ref())
                    .map(|s| String::from_utf8_lossy(&s.preview).into_owned()),
                stdout_bytes: guest.as_ref().and_then(|o| o.stdout.as_ref()).map(|s| s.object.bytes),
                stderr_bytes: guest.as_ref().and_then(|o| o.stderr.as_ref()).map(|s| s.object.bytes),
                stdout_ref: guest.as_ref().and_then(|o| o.stdout.as_ref()).map(|s| s.object.clone()),
                stderr_ref: guest.as_ref().and_then(|o| o.stderr.as_ref()).map(|s| s.object.clone()),
                truncated: guest.as_ref().is_some_and(|o| {
                    o.stdout.as_ref().is_some_and(|s| s.truncated)
                        || o.stderr.as_ref().is_some_and(|s| s.truncated)
                }),
                error: guest.as_ref().and_then(|o| o.transport_error.as_ref())
                    .map(|error| error.chars().take(1024).collect()),
            },
            "wasi-exec-result",
        )?;
        let observation = guest.map(|guest| WasiObservation {
            operation_id: invocation.operation_id,
            tool: resolved_tool.clone(),
            mount_profile,
            outcome: guest.outcome.map(|outcome| format!("{outcome:?}")),
            exit_code: guest.exit_code,
            stdout: guest.stdout.as_ref().map(StreamReport::from_evidence),
            stderr: guest.stderr.as_ref().map(StreamReport::from_evidence),
            transport_error: guest.transport_error,
        });
        let raw = self.seal(&observation, "wasi-exec-observation")?;
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(invocation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: "wasi.exec.v2".into(),
            source_instance_id: invocation.task_invocation.node_id.to_string(),
            source_event_key: None,
            producer_epoch: Some(invocation.task_invocation.epoch.0),
            producer_schema_version: Some("2".into()),
            raw_ref: raw,
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: if observation.is_some() {
                DecodeStatus::Decoded
            } else {
                DecodeStatus::Uninterpreted
            },
            observation_level: observation
                .as_ref()
                .and_then(|o| o.outcome.as_ref())
                .map(|_| ObservationLevel::RemoteCompleted),
            normalized_ref: Some(normalized),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store.record_external_evidence(
            invocation.operation_id,
            attempt.attempt_id,
            evidence,
            outcome,
            // Process completion is not an effect assessment. Only a real
            // terminal observation under an entirely read-only capability
            // closure proves there was no external writable surface.
            if observation.as_ref().is_some_and(|o| o.outcome.is_some())
                && no_writable_reach
            {
                EffectStatus::None
            } else {
                EffectStatus::Unknown
            },
        )
    }

    /// Record an explicit `TOOL_*` resolution refusal as the task's real
    /// outcome. The model learns the tool is unavailable/unsupported instead
    /// of the task silently parking forever.
    async fn resolve_failure(
        &self,
        invocation: NativeTaskInvocation,
        detail: String,
    ) -> Result<OperationRecord> {
        let refused: WasiExecInput = serde_json::from_value(invocation.input.clone())?;
        let tool = refused.tool;
        let mount_profile = refused.mount_profile;
        let frozen = FrozenInput {
            tool: tool.clone(),
            mount_profile,
            // No guest received capabilities after resolution was refused.
            mounts: vec![],
            args: vec![],
            env: BTreeMap::new(),
            network: vec![],
            stdin_len: 0,
            stdin_digest: Digest::blake3(b""),
            timeout_secs: 0,
            resolved_tool: ResolvedTool {
                name: tool.clone(),
                version: String::new(),
                abi: String::new(),
                digest: Digest::blake3(b""),
                bytes: 0,
                entrypoint: String::new(),
                imports: vec![],
                environment: None,
                capabilities: shenko_node::PackageDeclaration::unrecorded(),
                locked: None,
            },
        };
        let input_ref = self.seal(&frozen, "wasi-exec-frozen-input")?;
        let bindings = ResourceBindings {
            provider: "wasi.exec.v2".into(),
            account_identity: String::new(),
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: "tool_resolution".into(),
            extra: serde_json::json!({"tool": tool, "mount_profile": mount_profile, "mounts": []}),
        };
        let resource = self.seal(&bindings, "wasi-exec-binding")?;
        let acceptance = self.seal(&"explicit resolution refusal", "wasi-exec-acceptance")?;
        let retry = self.seal(&"no execution attempted", "wasi-exec-retry")?;
        let version = Self::version_ref()?;
        let (mut operation, mut attempt) = self.new_operation(
            &invocation,
            input_ref,
            resource,
            acceptance,
            retry,
            &version,
        )?;
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }
        let raw = self.seal(
            &serde_json::json!({
                "operation_id": invocation.operation_id,
                "tool": tool,
                "error": detail,
                "executed": false,
            }),
            "wasi-exec-observation",
        )?;
        let normalized = self.seal(
            &WasiExecResult {
                tool: tool.clone(),
                mount_profile,
                version: String::new(),
                digest: String::new(),
                environment: None,
                capabilities: shenko_node::PackageDeclaration::unrecorded(),
                outcome: None,
                exit_code: None,
                stdout_utf8: None,
                stderr_utf8: None,
                stdout_bytes: None,
                stderr_bytes: None,
                stdout_ref: None,
                stderr_ref: None,
                truncated: false,
                error: Some(detail),
            },
            "wasi-exec-result",
        )?;
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(invocation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: "wasi.exec.v2".into(),
            source_instance_id: invocation.task_invocation.node_id.to_string(),
            source_event_key: None,
            producer_epoch: Some(invocation.task_invocation.epoch.0),
            producer_schema_version: Some("2".into()),
            raw_ref: raw,
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: None,
            normalized_ref: Some(normalized),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store.record_external_evidence(
            invocation.operation_id,
            attempt.attempt_id,
            evidence,
            Some(OperationOutcome::Failed),
            EffectStatus::None,
        )
    }
}

#[async_trait]
impl NativeTaskHandler for WasiExecHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<WasiExecInput>()
    }

    fn joins_execution_on_cancel(&self) -> bool { true }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "wasi.exec".into(),
            definition_version: 2,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-wasi-exec/2".into(),
            authority_refs: vec!["wasm.managed_home.execute_installed_tool/v2".into()],
            prompt_section: Some(
                "wasi.exec/v2 运行已安装的 WASI preview1 工具（真实 WASM 模块在受管 \
                 挂载闭包内执行）：[delegate:wasi.exec:2] \
                 {\"tool\":\"名字\"或\"名字@版本\",\"args\":[...],\"env\":{\"K\":\"V\"},\
                 \"stdin_b64\":\"...\",\"timeout_secs\":60,\"mount_profile\":\"read_only\",\
                 \"network\":[{\"host\":\"127.0.0.1\",\"port\":22,\"resolve\":false,\
                 \"operations\":[{\"operation\":\"connect\"}]}]}。\
                 read_only 会真实撤销所有挂载写权限，不按工具名猜测；省略此字段默认 \
                 managed_home 保留声明权限。network 默认空，显式逐目标授权；\
                 文件只读不撤销网络，网络或 RW effects 仍未知且不能 T2/自动重放。\
                 argv[0] 是已安装工具名；\
                 未安装的名字返回明确 TOOL_UNAVAILABLE，已声明但未移植的具名目标返回 \
                 TOOL_UNSUPPORTED，宿主工具不会被冒名顶替。包声明的权限需求（挂载路径、\
                 环境变量、宿主能力、网络目标）按本次真实授权逐项核验，未满足时返回 \
                 TOOL_CAPABILITY_UNSUPPORTED/TOOL_MOUNT_*/TOOL_ENV_MISSING 等明确原因，\
                 不会降级运行。截止/取消在 guest epoch \
                 checkpoint 生效；阻塞 host call 不承诺硬期限，worker 总会 join。"
                    .into(),
            ),
        })
    }

    /// effect contract of `wasi.exec.v2`.
    ///
    /// The guest runs inside the real WASM runtime with the mount closure the
    /// home manifest declares. A read-only profile withdraws every write
    /// capability, so the guest's reach is the declared one; a managed home
    /// with writable mounts may change files, and that change is not undone
    /// by a reset of the run. Cancellation takes effect at a guest epoch
    /// checkpoint; a blocked host call is not promised a hard deadline.
    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![EffectContractBuilder::new(
            descriptor.implementation_ref.plugin_id,
            descriptor.implementation(),
            "wasi.exec.v2",
            descriptor.definition_version,
        )
        .resource("wasm_module", "installed_tool_unit", ResourceAccess::Execute)
        .resource("managed_home_mounts", "mount_profile", ResourceAccess::ReadWrite)
        .resource("network_targets", "explicit_network_grant", ResourceAccess::ReadWrite)
        .action(EffectActionKind::Cancel)
        .action(EffectActionKind::Reset)
        .idempotency(IdempotencyGuarantee::None)
        .external_effect(ExternalEffect {
            kind: "guest_file_write".into(),
            description: "the guest may write into the declared managed-home mounts; a read_only profile withdraws that reach, a managed_home profile keeps it".into(),
            reversible: false,
            compensation_possible: false,
        })
        .external_effect(ExternalEffect {
            kind: "guest_network".into(),
            description: "only explicitly granted endpoints are opened after T1; peer effects remain unknown even with read-only mounts, and a lost connection is never automatically replayed".into(),
            reversible: false,
            compensation_possible: false,
        })
        .external_effect(ExternalEffect {
            kind: "guest_process".into(),
            description: "the guest runs real WASI code inside the WasmRuntime; its side effects happen under the guest, not in the host ledger".into(),
            reversible: false,
            compensation_possible: false,
        })
        .cancel(CancelContract {
            can_cancel_before_start: true,
            can_cancel_in_flight: true,
            cancel_confirms_stopped: false,
            may_have_partial_effect: true,
        })
        .checkpoint(CheckpointContract {
            capturable: vec!["guest epoch checkpoint".into()],
            excluded: vec!["host mounts outside the declared closure".into()],
            coordinated: false,
            consistency: "guest_epoch".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "an in-flight guest is not re-run; the attempt stays queryable".into(),
            on_uninstall: "the definition is withdrawn; a running guest is joined before the worker exits and its evidence stays readable".into(),
            on_crash: "the guest may have written files; the attempt stays unknown until it is reconciled".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()])
    }

    /// The capability this definition offers while it is installed.
    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "native.wasi.exec".into(),
            version: "2".into(),
            description: "Run an installed named WASI preview1 tool in the real WasmRuntime under the declared mount closure".into(),
            usage: Some("delegate:wasi.exec:2 {\"tool\":\"name@version\",\"args\":[],\"mount_profile\":\"read_only\"}".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == "wasi.exec.v2",
            "original_operation_contract_mismatch"
        );
        // A guest run has no durable provider handle. A controller restart
        // mid-attempt is not proof the guest never ran: keep the uncertainty
        // as E1 and never execute a second attempt during reconcile.
        if operation.state == OperationState::InFlight {
            let attempt = self.store.external_operation_attempt(operation_id)?;
            if attempt.dispatch_stage != AttemptDispatchStage::Ended {
                let raw = self.seal(
                    &serde_json::json!({
                        "operation_id": operation_id,
                        "attempt_id": attempt.attempt_id,
                        "observation": "controller recovered without a conclusive guest result",
                        "guest_stop_proven": false
                    }),
                    "wasi-exec-recovery",
                )?;
                let evidence = EvidenceReceipt {
                    record_schema_version: 1,
                    receipt_id: EntityId::new(),
                    operation_id: Some(operation_id),
                    attempt_id: Some(attempt.attempt_id),
                    source_id: "wasi.exec.recovery.v2".into(),
                    source_instance_id: self.store.capabilities.incarnation.to_string(),
                    source_event_key: Some(format!("controller-recovery:{}", attempt.attempt_id)),
                    producer_epoch: None,
                    producer_schema_version: Some("2".into()),
                    raw_ref: raw,
                    decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
                    decode_status: DecodeStatus::Decoded,
                    observation_level: None,
                    normalized_ref: None,
                    observed_at: Some(chrono::Utc::now()),
                    received_commit: operation.prepared_commit,
                };
                return self.store.record_external_evidence(
                    operation_id,
                    attempt.attempt_id,
                    evidence,
                    None,
                    EffectStatus::Unknown,
                );
            }
        }
        Ok(operation)
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SlotPointer {
    schema_version: u32,
    slot_dir: PathBuf,
}

/// Resolve the active slot's SQLite database path from `<data_dir>/current-slot`
/// using the same containment rules as `shenko_update::slots::resolve_live_slot`,
/// falling back to `<data_dir>/shenko.db` only when no slot pointer exists.
fn resolve_live_slot_db(data_dir: &std::path::Path) -> Result<PathBuf> {
    let pointer_path = data_dir.join("current-slot");
    let bytes = match fs::read(&pointer_path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(data_dir.join("shenko.db"));
        }
        Err(error) => return Err(error.into()),
    };
    let pointer: SlotPointer = serde_json::from_slice(&bytes)?;
    ensure!(
        pointer.schema_version == 1,
        "unsupported current-slot pointer schema {}",
        pointer.schema_version
    );
    let root = data_dir.canonicalize()?;
    let slot = pointer.slot_dir.canonicalize()?;
    ensure!(
        slot == root || slot.parent() == Some(root.join("versions").as_path()),
        "selected slot is outside this installation's declared slot roots"
    );
    let db_path = slot.join("shenko.db");
    ensure!(
        db_path.is_file(),
        "selected slot database {} is missing",
        db_path.display()
    );
    Ok(db_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::agent::CallContext;

    fn temp_dir(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("shenko-wasi-task-{tag}-{}", EntityId::new()))
    }

    fn invocation(input: serde_json::Value) -> Result<NativeTaskInvocation> {
        let task_id = EntityId::new();
        Ok(NativeTaskInvocation {
            child_tools: None,
            cancellation: Default::default(),
            context: CallContext {
                caller_instance_id: EntityId::new(),
                role_revision: "native-wasi-exec/2".into(),
                task_id: Some(task_id),
                expected_task_revision: Some(1),
                invocation_id: Some(EntityId::new()),
                controller_epoch: ControllerEpoch(1),
                software_generation: RuntimeGeneration::default(),
                authority_refs: vec![],
                trace_id: EntityId::new(),
            },
            task_invocation: shenko_types::task::TaskInvocation {
                task_id,
                task_revision: TaskRevision(1),
                record_revision: RecordRevision(1),
                invocation_id: EntityId::new(),
                epoch: ControllerEpoch(1),
                software_generation: RuntimeGeneration::default(),
                worker_id: EntityId::new(),
                node_id: EntityId::new(),
            },
            task: TaskRecord {
                record_schema_version: 1,
                task_id,
                task_revision: TaskRevision(1),
                record_revision: RecordRevision(1),
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                owner: TaskOwner::Conversation {
                    id: EntityId::new(),
                },
                background: false,
                kind: "wasi.exec".into(),
                definition_version: 2,
                implementation_ref: ImplementationRef {
                    plugin_id: EntityId::new(),
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 1,
                },
                input_ref: ObjectRef {
                    digest: Digest::blake3(b"input"),
                    bytes: 5,
                    media_type: "application/json".into(),
                    store_namespace: "test".into(),
                    locator: "fixture".into(),
                    codec: SchemaRef {
                        name: "fixture".into(),
                        major: 1,
                        digest: Digest::blake3(b"codec"),
                    },
                },
                state: TaskState::Pending {
                    checkpoint_ref: None,
                },
                abort_request: None,
                memos: serde_json::Map::new(),
                residual_case_ids: vec![],
                created_by_step_id: None,
                dispatch_eligibility: DispatchEligibility::Ready,
                no_progress_crashes: 0,
                first_run_at: None,
                terminal_at: None,
                created_commit: CommitRef::new(EntityId::new(), LedgerSeq::ZERO),
                updated_commit: CommitRef::new(EntityId::new(), LedgerSeq::ZERO),
            },
            operation_id: EntityId::new(),
            authority: AuthorityRef {
                delegation_id: task_id,
                delegation_revision: RecordRevision(1),
                decision_ref: EntityId::new(),
            },
            input,
        })
    }

    /// Resolution failures are classified as explicit TOOL_* refusals (the
    /// model's real answer), while malformed inputs are faults: a declared
    /// named target with no artifact reports TOOL_UNSUPPORTED; oversized argv
    /// and undecodable stdin fail validation before any execution.
    #[test]
    fn prepare_classifies_tool_refusal_versus_input_faults() -> Result<()> {
        let dir = temp_dir("prepare");
        fs::create_dir_all(&dir)?;
        let store = Arc::new(shenko_store::store::Store::open(
            dir.join("shenko.db"),
            dir.join("cas"),
        )?);
        let handler = WasiExecHandler::new(store, vec![], dir.clone());

        match handler.prepare(&invocation(serde_json::json!({"tool": "toybox"}))?) {
            Err(PrepareError::Refusal(detail)) => {
                assert!(detail.contains("TOOL_UNSUPPORTED:toybox"), "{detail}")
            }
            other => panic!("expected TOOL_UNSUPPORTED refusal, got {other:?}"),
        }
        let oversized = "x".repeat(MAX_ARG_BYTES + 1);
        match handler.prepare(&invocation(serde_json::json!({
            "tool": "fixture", "args": [oversized]
        }))?) {
            Err(PrepareError::Fault(_)) => {}
            other => panic!("expected bounds fault, got {other:?}"),
        }
        match handler.prepare(&invocation(serde_json::json!({
            "tool": "fixture", "stdin_b64": "!!!"
        }))?) {
            Err(PrepareError::Fault(_)) => {}
            other => panic!("expected base64 fault, got {other:?}"),
        }
        fs::remove_dir_all(&dir).ok();
        Ok(())
    }

    fn encode_leb_u32(mut value: u32, out: &mut Vec<u8>) {
        loop {
            let mut byte = (value & 0x7f) as u8;
            value >>= 7;
            if value != 0 {
                byte |= 0x80;
            }
            out.push(byte);
            if value == 0 {
                break;
            }
        }
    }

    fn encode_wasm_section(id: u8, body: &[u8], out: &mut Vec<u8>) {
        out.push(id);
        encode_leb_u32(body.len() as u32, out);
        out.extend_from_slice(body);
    }

    fn encode_wasm_str(text: &str, out: &mut Vec<u8>) {
        encode_leb_u32(text.len() as u32, out);
        out.extend_from_slice(text.as_bytes());
    }

    /// Encode a minimal valid WASI preview1 command module that writes
    /// `payload` to stdout via `wasi_snapshot_preview1.fd_write`.
    fn test_wasi_stdout_module(payload: &[u8]) -> Vec<u8> {
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        let mut types = vec![2, 0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f, 0x60, 0, 0];
        encode_wasm_section(1, &types, &mut wasm);
        types.clear();

        let mut imports = vec![1];
        encode_wasm_str("wasi_snapshot_preview1", &mut imports);
        encode_wasm_str("fd_write", &mut imports);
        imports.extend_from_slice(&[0x00, 0x00]);
        encode_wasm_section(2, &imports, &mut wasm);

        encode_wasm_section(3, &[1, 1], &mut wasm);
        encode_wasm_section(5, &[1, 0x00, 1], &mut wasm);

        let mut exports = vec![2];
        encode_wasm_str("memory", &mut exports);
        exports.extend_from_slice(&[0x02, 0]);
        encode_wasm_str("_start", &mut exports);
        exports.extend_from_slice(&[0x00, 1]);
        encode_wasm_section(7, &exports, &mut wasm);

        let func_body = vec![0, 0x41, 1, 0x41, 0, 0x41, 1, 0x41, 8, 0x10, 0, 0x1a, 0x0b];
        let mut code = vec![1];
        encode_leb_u32(func_body.len() as u32, &mut code);
        code.extend_from_slice(&func_body);
        encode_wasm_section(10, &code, &mut wasm);

        let mut data_bytes = Vec::with_capacity(16 + payload.len());
        data_bytes.extend_from_slice(&16u32.to_le_bytes());
        data_bytes.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        data_bytes.extend_from_slice(&[0u8; 8]);
        data_bytes.extend_from_slice(payload);
        let mut data = vec![1, 0x00, 0x41, 0, 0x0b];
        encode_leb_u32(data_bytes.len() as u32, &mut data);
        data.extend_from_slice(&data_bytes);
        encode_wasm_section(11, &data, &mut wasm);
        wasm
    }

    #[test]
    fn wasi_exec_resolves_live_slot_after_ab_update_and_enforces_plugin_root_lifecycle() -> Result<()> {
        let dir = temp_dir("ab-slot-lifecycle");
        fs::create_dir_all(&dir)?;
        let result = (|| -> Result<()> {
            // Simulate post-A/B-update layout: stale retired slot A DB at
            // `<data_dir>/shenko.db`, active slot B at `<data_dir>/versions/gen-b/shenko.db`,
            // and `<data_dir>/current-slot` pointing to `versions/gen-b`.
            let _stale_store_a = Store::open(dir.join("shenko.db"), dir.join("cas"))?;
            let slot_b = dir.join("versions").join("gen-b");
            fs::create_dir_all(&slot_b)?;
            let store_b = Arc::new(Store::open(slot_b.join("shenko.db"), dir.join("cas"))?);
            shenko_update::slots::publish_current_slot(&dir, &slot_b)?;

            let mut node = Node::open(&dir.join("node"))?;
            let wasm_bytes = test_wasi_stdout_module(b"post-ab-ok\n");
            let wasm_path = dir.join("probe.wasm");
            fs::write(&wasm_path, &wasm_bytes)?;
            let installed = shenko_wasm::install_wasi_plugin(
                &mut node,
                &store_b,
                &dir.join("tools"),
                &shenko_wasm::WasiPluginInstallRequest {
                    name: "slot-probe".into(),
                    version: "0.1.0".into(),
                    entrypoint: "/tools/slot-probe".into(),
                    source: shenko_wasm::ToolSource {
                        uri: "local://test".into(),
                        release: "0.1.0".into(),
                        provenance: "source_build:test".into(),
                    },
                    license: Some("MIT".into()),
                    expected_digest: None,
                    expected_sha256: None,
                    artifact_path: wasm_path,
                    capabilities: shenko_node::PackageDeclaration::unrecorded(),
                    sync_environment: true,
                },
            )?;
            drop(node);

            let gen_b = RuntimeGeneration::new("gen-b");
            let plugin_id = EntityId::new();
            let identity = shenko_types::plugin_runtime::PluginRootIdentity {
                unit_id: installed.unit_id.clone(),
                unit_revision: installed.version.clone(),
                unit_artifact_digest: installed.digest.clone(),
                plugin_id,
                implementation: VersionedRef {
                    artifact: ArtifactRef {
                        digest: installed.digest.clone(),
                        locator: installed.cas_object.locator.clone(),
                    },
                    symbol: "_start".into(),
                    schema: SchemaRef {
                        name: "wasi.preview1.command".into(),
                        major: 1,
                        digest: Digest::blake3(b"wasi.preview1.command/1"),
                    },
                },
                provider_ids: vec!["wasi.tool.slot-probe".into()],
                capability_ids: vec!["wasi.tool.slot-probe".into()],
            };
            let installation_id = identity.installation_id();

            store_b.prepare_plugin_root(
                &identity,
                &shenko_types::plugin_runtime::PluginPrepareRequest {
                    runtime_generation: gen_b.clone(),
                    artifact: shenko_types::plugin_runtime::PluginArtifactBinding::StoreCas {
                        object: installed.cas_object.clone(),
                    },
                    reason: "prepared".into(),
                    evidence: vec![],
                },
            )?;

            let handler = WasiExecHandler::new(Arc::clone(&store_b), vec![], dir.clone());
            let mut inv = invocation(serde_json::json!({ "tool": "slot-probe@0.1.0" }))?;
            inv.task_invocation.software_generation = gen_b.clone();

            // Prepared (not attached) -> refused loudly with TOOL_NOT_ATTACHED.
            match handler.prepare(&inv) {
                Err(PrepareError::Refusal(detail)) => {
                    ensure!(detail.contains("TOOL_NOT_ATTACHED"), "{detail}");
                }
                other => anyhow::bail!("expected TOOL_NOT_ATTACHED, got {other:?}"),
            }

            store_b.publish_plugin_root(
                installation_id,
                &shenko_types::plugin_runtime::PluginPublishRequest {
                    runtime_generation: gen_b.clone(),
                    observed_registry_revision: 1,
                    observed_capability_revision: 1,
                    observed_hook_graph_digest: None,
                    reason: "published".into(),
                    evidence: vec![],
                },
            )?;
            store_b.attach_plugin_root(
                installation_id,
                &shenko_types::plugin_runtime::PluginAttachRequest {
                    runtime_generation: gen_b.clone(),
                    observed_registry_revision: 2,
                    observed_capability_revision: 2,
                    reason: "attached".into(),
                    evidence: vec![],
                },
            )?;

            // Attached to gen-b -> prepare resolves current-slot (versions/gen-b) and admits!
            let (frozen, loaded_bytes, _) = handler
                .prepare(&inv)
                .map_err(|err| anyhow::anyhow!("attached plugin should prepare: {err:?}"))?;
            ensure!(frozen.resolved_tool.digest == installed.digest);
            ensure!(loaded_bytes == wasm_bytes);

            // Wrong runtime generation -> refused with TOOL_GENERATION_MISMATCH.
            let mut wrong_gen = invocation(serde_json::json!({ "tool": "slot-probe@0.1.0" }))?;
            wrong_gen.task_invocation.software_generation = RuntimeGeneration::new("gen-a");
            match handler.prepare(&wrong_gen) {
                Err(PrepareError::Refusal(detail)) => {
                    ensure!(detail.contains("TOOL_GENERATION_MISMATCH"), "{detail}");
                }
                other => anyhow::bail!("expected TOOL_GENERATION_MISMATCH, got {other:?}"),
            }

            // Retired -> refused with TOOL_RETIRED even with explicit name@version.
            store_b.retire_plugin_root(
                installation_id,
                &shenko_types::plugin_runtime::PluginRetireRequest {
                    runtime_generation: gen_b,
                    reason: "fault observed".into(),
                    artifact_retained: true,
                    evidence: vec![],
                },
            )?;
            match handler.prepare(&inv) {
                Err(PrepareError::Refusal(detail)) => {
                    ensure!(detail.contains("TOOL_RETIRED"), "{detail}");
                }
                other => anyhow::bail!("expected TOOL_RETIRED, got {other:?}"),
            }
            Ok(())
        })();
        let _ = fs::remove_dir_all(&dir);
        result
    }
}
