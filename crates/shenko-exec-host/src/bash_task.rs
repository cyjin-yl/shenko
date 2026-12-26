//! `bash` — one command line for a model child, run by the `bash` WASM module
//! over the managed workspace.
//!
//! The guest gets the workspace mounts and one stream to this handler. The
//! tools granted to the child are commands in the shell: each use is one JSON
//! line `{id, kind, version, input}` on the stream and one line
//! `{id, outcome, result}` back. The handler checks the grant and runs the call
//! as an ordinary recorded subtask of the `bash` task.
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_kernel::task::{
    ChildToolCall, ChildToolRuntime, NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation,
    ShellTool,
};
use shenko_store::{Store, external::MODEL_CHILD_KIND};
use shenko_types::{
    effect::{
        CancelContract, CheckpointContract, EffectActionKind, EffectContract, EffectContractBuilder,
        ExternalEffect, GuaranteeBasis, IdempotencyGuarantee, LifecycleContract, ResourceAccess,
    },
    ids::EntityId,
    object::{Digest, ObjectRef},
    operation::{
        AttemptDispatchStage, EffectStatus, OperationOutcome, OperationRecord, OperationState,
        ResourceBindings,
    },
    output::ModelChildTool,
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskRecord},
};
use shenko_wasm::{
    BoundedOutputPipe, MemoryInputPipe, MountMode, MountSpec, PreparedModule, WasiCancellation, WasiCommand,
    WasiResourceLimits, WasiRunControl, WasiRunOutcome, WasmRuntime,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

use crate::bash_inbox::OpenInbox;
use crate::research_task::{operation_parts, record_outcome, seal};
use crate::wasi_task::{PrepareError, WasiExecHandler};

pub const BASH_KIND: &str = "bash";
/// The installed WASM tool that holds the shell.
pub const BASH_TOOL: &str = "bash";
const OPERATION: &str = "bash.v1";
const CONTRACT: &[u8] = b"shenko.bash/v1: run one command line in the digest-verified shell module \
    over the managed workspace mounts; every tool call it makes is a separate recorded subtask \
    under the grant and budget of the nearest model child, or the subject's own tools; an \
    interrupted run is never repeated";

const MAX_COMMAND_BYTES: usize = 64 * 1024;
const DEFAULT_TIMEOUT_SECS: u64 = 120;
const MAX_TIMEOUT_SECS: u64 = 600;
const MAX_MEMORY_BYTES: usize = 512 * 1024 * 1024;
/// The shell ends itself at the time limit and then has this long to write what
/// the script printed. A shell that is stuck in one step is stopped after it.
const WIND_DOWN: Duration = Duration::from_secs(5);
/// What the guest may write to one stream. The shell itself stops earlier.
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
/// What a child sees of each stream, counted as JSON text. Together they stay
/// below the 16 KiB at which a child's tool result is cut.
const SHOWN_STDOUT_BYTES: usize = 11 * 1024;
const SHOWN_STDERR_BYTES: usize = 3 * 1024;
/// Where a command finds the stored objects that it names.
const OBJECTS_GUEST_PATH: &str = "/objects";
/// What the named objects of one command may hold together.
const MAX_OBJECT_BYTES: u64 = 256 * 1024 * 1024;
/// The longest line the shell may send for one tool call.
const MAX_CALL_BYTES: u64 = 1024 * 1024;
/// Size and I/O bounds for guest-installed `/home/.local/bin/*.wasm` binaries.
const MAX_LOCAL_WASM_BYTES: usize = 64 * 1024 * 1024;
const MAX_LOCAL_WASM_ARGS: usize = 256;
const MAX_LOCAL_WASM_ARG_BYTES: usize = 256 * 1024;
const MAX_LOCAL_WASM_STDIN_BYTES: usize = 512 * 1024;
const MAX_LOCAL_WASM_OUTPUT_BYTES: usize = 2 * 1024 * 1024;
const LOCAL_BIN_SUBDIRS: &[&str] = &[".local", "bin"];
const WASM_MAGIC: &[u8; 4] = b"\0asm";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct BashInput {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Serialize)]
struct FrozenInput {
    command: String,
    timeout_secs: u64,
    shell: Digest,
    mounts: Vec<MountSpec>,
    /// The model child whose grant and budget the tool calls use. None: the
    /// subject started the shell and calls its own tools.
    child_task_id: Option<EntityId>,
    tools: Vec<ModelChildTool>,
}

/// Read-only discovery metadata for an installed node command that is not
/// granted to this shell. Never grants authority.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
struct AvailableViaDelegation {
    name: String,
    kinds: Vec<String>,
}

/// One request as the shell sends it over `SHENKO_HOST_STREAM`.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum GuestRequest {
    WasmBin(GuestWasmBinCall),
    Tool(GuestCall),
}

impl GuestRequest {
    fn id(&self) -> u64 {
        match self {
            Self::WasmBin(call) => call.id,
            Self::Tool(call) => call.id,
        }
    }
}

/// One tool call as the shell sends it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestCall {
    id: u64,
    kind: String,
    version: u32,
    input: Value,
}

/// One `/home/.local/bin/*.wasm` execution request from the shell.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GuestWasmBinCall {
    id: u64,
    wasm_bin: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    stdin_b64: String,
}

struct Prepared {
    frozen: FrozenInput,
    module: Arc<PreparedModule>,
    request: Vec<u8>,
    objects: Option<OpenObjects>,
    inbox: Option<OpenInbox>,
}

/// Copies of the stored objects that one command names, such as a file that
/// someone sent. They go when the command ends.
struct OpenObjects(PathBuf);

impl OpenObjects {
    /// `None` when the command names no object of this store.
    fn open(store: &Store, command: &str, base: &Path) -> std::result::Result<Option<Self>, PrepareError> {
        let fault = |error: anyhow::Error| PrepareError::Fault(error);
        let mut named = Vec::new();
        let mut bytes = 0;
        for hash in object_numbers(command) {
            let digest = Digest(format!("blake3:{hash}"));
            if let Some(length) = store.cas.object_len(&digest).map_err(|error| fault(error.into()))? {
                bytes += length;
                named.push((hash, digest));
            }
        }
        if named.is_empty() {
            return Ok(None);
        }
        if bytes > MAX_OBJECT_BYTES {
            return Err(PrepareError::Refusal(format!(
                "the stored objects in this command have {} MB together; {} MB fit in one command",
                bytes >> 20, MAX_OBJECT_BYTES >> 20,
            )));
        }
        // A host that stopped during a command left its copies behind.
        for left in std::fs::read_dir(base).into_iter().flatten().flatten() {
            let age = left.metadata().and_then(|about| about.modified()).ok().and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age > Duration::from_secs(2 * MAX_TIMEOUT_SECS)) {
                let _ = std::fs::remove_dir_all(left.path());
            }
        }
        let opened = Self(base.join(EntityId::new().to_string()));
        std::fs::create_dir_all(&opened.0).map_err(|error| fault(error.into()))?;
        for (hash, digest) in named {
            let bytes = store.cas.read_object(&digest).map_err(|error| fault(error.into()))?;
            std::fs::write(opened.0.join(hash), bytes).map_err(|error| fault(error.into()))?;
        }
        Ok(Some(opened))
    }

    fn mount(&self) -> MountSpec {
        MountSpec::new(self.0.clone(), OBJECTS_GUEST_PATH, MountMode::ReadOnly, false, false)
    }
}

impl Drop for OpenObjects {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(path = %self.0.display(), %error, "the objects of a finished command stay behind");
        }
    }
}

/// The command with the store's own path of an object replaced by its path in
/// the shell. A message about a received file names the first one.
fn with_guest_paths(command: &str, cas: &Path) -> String {
    let mut command = command.to_owned();
    for hash in object_numbers(&command.clone()) {
        let path = cas.join(&hash[..2]).join(&hash[2..4]).join(hash);
        let (path, guest) = (path.to_string_lossy(), format!("{OBJECTS_GUEST_PATH}/{hash}"));
        command = command.replace(&format!("file://{path}"), &guest).replace(&*path, &guest);
    }
    command
}

/// The complete object numbers in a command, each one once.
fn object_numbers(command: &str) -> BTreeSet<&str> {
    command
        .split(|letter: char| !letter.is_ascii_alphanumeric())
        .filter(|word| word.len() == 64 && word.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
        .collect()
}

struct GuestRun {
    /// How the run ended, or why it trapped or did not start.
    end: std::result::Result<WasiRunOutcome, String>,
    stdout: String,
    stderr: String,
    stdout_overflow: bool,
    stderr_overflow: bool,
    elapsed_ms: u64,
}

pub struct BashHandler {
    store: Arc<Store>,
    mounts: Vec<MountSpec>,
    tools: WasiExecHandler,
    objects: PathBuf,
    inbox: PathBuf,
    /// The compiled shell. Compiling takes longer than most commands.
    module: Mutex<Option<(Digest, Arc<PreparedModule>)>>,
}

impl BashHandler {
    pub fn new(store: Arc<Store>, mounts: Vec<MountSpec>, data_dir: PathBuf) -> Self {
        let objects = data_dir.join("shell-objects");
        let inbox = data_dir.join("shell-inbox");
        Self {
            objects,
            inbox,
            tools: WasiExecHandler::new(Arc::clone(&store), mounts.clone(), data_dir),
            store,
            mounts,
            module: Mutex::new(None),
        }
    }

    /// Whether this installation has the shell module.
    pub fn installed(&self) -> bool {
        self.tools.selects(BASH_TOOL)
    }

    fn plugin_id() -> EntityId {
        EntityId::derived("shenko.builtin-plugin", BASH_TOOL.as_bytes())
    }

    async fn shell(
        &self,
        invocation: &NativeTaskInvocation,
    ) -> std::result::Result<(Digest, Arc<PreparedModule>), PrepareError> {
        let (digest, bytes) = {
            let (node, record) =
                self.tools.open_tool(BASH_TOOL, &invocation.task_invocation.software_generation)?;
            if let Some((digest, module)) = self.module.lock().as_ref()
                && *digest == record.digest
            {
                return Ok((digest.clone(), Arc::clone(module)));
            }
            let (bytes, _) = self.tools.tool_bytes(&node, &record)?;
            (record.digest, bytes)
        };
        // Compiling takes seconds, which an async worker must not spend.
        let module = tokio::task::spawn_blocking(move || PreparedModule::new(&bytes))
            .await
            .map_err(|error| PrepareError::Fault(error.into()))?
            .map_err(PrepareError::Fault)?;
        let module = Arc::new(module);
        *self.module.lock() = Some((digest.clone(), Arc::clone(&module)));
        Ok((digest, module))
    }

    async fn prepare(
        &self,
        invocation: &NativeTaskInvocation,
        runtime: &dyn ChildToolRuntime,
    ) -> std::result::Result<Prepared, PrepareError> {
        let refuse = |reason: String| PrepareError::Refusal(reason);
        let input: BashInput = serde_json::from_value(invocation.input.clone())
            .map_err(|error| refuse(format!("the input is not {{\"command\":\"...\"}}: {error}")))?;
        if input.command.trim().is_empty() || input.command.len() > MAX_COMMAND_BYTES {
            return Err(refuse(format!("command must have 1..={MAX_COMMAND_BYTES} bytes")));
        }
        let timeout_secs = input.timeout_secs.unwrap_or(DEFAULT_TIMEOUT_SECS);
        if !(1..=MAX_TIMEOUT_SECS).contains(&timeout_secs) {
            return Err(refuse(format!("timeout_secs must be 1..={MAX_TIMEOUT_SECS}")));
        }
        let (child_task_id, granted) = match self
            .store
            .granting_model_child(invocation.task.task_id)
            .map_err(PrepareError::Fault)?
        {
            Some((child, granted)) => (Some(child), granted),
            None if invocation.task.created_by_step_id.is_some() => (None, runtime.subject_tools()),
            None => return Err(refuse("bash runs only for the subject or a model child".into())),
        };
        // A nested child or a second shell is not a shell command.
        let tools: Vec<_> = granted
            .into_iter()
            .filter(|tool| tool.kind != MODEL_CHILD_KIND && tool.kind != BASH_KIND)
            .collect();
        let (shell, module) = self.shell(invocation).await?;
        let (store, command, base, inbox_base, agent_id) = (
            Arc::clone(&self.store),
            input.command.clone(),
            self.objects.clone(),
            self.inbox.clone(),
            invocation.task.agent_id,
        );
        let (objects, inbox) = tokio::task::spawn_blocking(move || {
            let objects = OpenObjects::open(&store, &command, &base)?;
            let inbox = OpenInbox::open(
                &store,
                agent_id,
                &inbox_base,
                Duration::from_secs(2 * MAX_TIMEOUT_SECS),
            )?;
            Ok::<_, PrepareError>((objects, inbox))
        })
        .await
        .map_err(|error| PrepareError::Fault(error.into()))??;
        let mut mounts = self.mounts.clone();
        mounts.extend(objects.as_ref().map(OpenObjects::mount));
        mounts.push(inbox.mount());
        let granted_shell = runtime.shell_tools(&tools);
        let ungranted = available_via_delegation(runtime, &tools, &granted_shell);
        let request = guest_request(
            &with_guest_paths(&input.command, self.store.cas.base()),
            &mounts,
            &granted_shell,
            &ungranted,
            timeout_secs,
            child_task_id.unwrap_or(invocation.task.agent_id),
        );
        Ok(Prepared {
            frozen: FrozenInput {
                command: input.command,
                timeout_secs,
                shell,
                mounts,
                child_task_id,
                tools,
            },
            module,
            request: serde_json::to_vec(&request).map_err(|error| PrepareError::Fault(error.into()))?,
            objects,
            inbox: Some(inbox),
        })
    }

    async fn run(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let runtime = invocation.child_tools.clone().context("bash needs the native tool runtime")?;
        let prepared = match self.prepare(&invocation, runtime.as_ref()).await {
            Ok(prepared) => Ok(prepared),
            Err(PrepareError::Refusal(reason)) => Err(reason),
            Err(PrepareError::Fault(error)) => return Err(error),
        };
        let sealed = match &prepared {
            Ok(prepared) => seal(&self.store, &prepared.frozen, "bash-frozen-input")?,
            Err(_) => seal(&self.store, &invocation.input, "bash-frozen-input")?,
        };
        let (mut operation, mut attempt) = operation_parts(
            &self.store, &invocation, CONTRACT, Self::plugin_id(), OPERATION, "bash.execute",
            "bash-result-v1", "managed_workspace", sealed,
        )?;
        operation.effect_status = EffectStatus::Unknown;
        operation.resource_bindings_ref = seal(
            &self.store,
            &ResourceBindings {
                provider: OPERATION.into(),
                account_identity: String::new(),
                runtime_node: invocation.task_invocation.node_id.to_string(),
                mount_generation: 0,
                capability_level: "managed_workspace".into(),
                extra: json!({"mounts": self.mounts}),
            },
            "bash-binding",
        )?;
        operation.acceptance_predicate_ref =
            seal(&self.store, &"the shell exited and its exit status is known", "bash-acceptance")?;
        operation.retry_contract_ref = seal(
            &self.store,
            &"an interrupted command line is never run again by the host",
            "bash-retry",
        )?;
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation, &mut operation, &mut attempt,
        )? {
            return Ok(existing);
        }
        let (result, outcome, effect) = match prepared {
            Err(reason) => (json!({"error": reason}), OperationOutcome::Failed, EffectStatus::None),
            Ok(prepared) => self.run_shell(&invocation, runtime, prepared).await?,
        };
        record_outcome(&self.store, &operation, &attempt, OPERATION, &result, outcome, effect)
    }

    /// Run the shell on its own thread and serve its tool calls until it ends.
    async fn run_shell(
        &self,
        invocation: &NativeTaskInvocation,
        runtime: Arc<dyn ChildToolRuntime>,
        prepared: Prepared,
    ) -> Result<(Value, OperationOutcome, EffectStatus)> {
        let Prepared { frozen, module, request, objects, inbox } = prepared;
        let (host, guest) = shenko_wasm::host_stream_pair().context("connect the shell stream")?;
        let stop = WasiCancellation::default();
        // The guest thread also stops when this future is dropped.
        let _stop_on_drop = StopOnDrop(stop.clone());
        let started = tokio::time::Instant::now();
        let timeout = Duration::from_secs(frozen.timeout_secs);
        let mut shell = tokio::task::spawn_blocking({
            let (mounts, stop) = (frozen.mounts.clone(), stop.clone());
            move || {
                let _objects = objects;
                let _inbox = inbox;
                run_guest(&module, mounts, request, guest, timeout + WIND_DOWN, stop)
            }
        });
        let calls = invocation.cancellation.child_token();
        let bridge = Bridge {
            store: &self.store,
            runtime,
            invocation,
            granted: &frozen.tools,
            mounts: &frozen.mounts,
            deadline: started + timeout,
            cancellation: calls.clone(),
            answered: AtomicU64::new(0),
            images: std::sync::Mutex::new(Vec::new()),
        };
        let serve = bridge.serve(host);
        tokio::pin!(serve);
        let mut serving = true;
        let mut expired = None;
        let mut poll = tokio::time::interval(Duration::from_millis(100));
        let guest = loop {
            tokio::select! {
                biased;
                run = &mut shell => break run,
                served = &mut serve, if serving => {
                    serving = false;
                    if let Err(error) = served {
                        tracing::warn!(%error, "bash tool stream ended");
                    }
                }
                // A tool call must not hold the shell past its limit.
                () = tokio::time::sleep_until(started + timeout), if !calls.is_cancelled() => {
                    expired = Some(frozen.timeout_secs);
                    calls.cancel();
                }
                _ = poll.tick() => {
                    let aborted = match self.store.external_task(invocation.task.task_id) {
                        Ok(task) => task.abort_request.is_some(),
                        // Without the durable record nobody can stop the run.
                        Err(_) => true,
                    };
                    if aborted || invocation.cancellation.is_cancelled() {
                        stop.cancel();
                        calls.cancel();
                    }
                }
            }
        };
        // A call the shell no longer waits for is stopped and joined.
        calls.cancel();
        if serving {
            let _ = serve.await;
        }
        let guest = guest.context("shell thread failed")?;
        let images = std::mem::take(
            &mut *bridge
                .images
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        Ok(settle(guest, expired, bridge.answered.load(Ordering::Relaxed), images))
    }
}

struct StopOnDrop(WasiCancellation);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Read-only list of installed commands on this node that exist in the
/// registry but were not granted to this shell.
fn available_via_delegation(
    runtime: &dyn ChildToolRuntime,
    granted: &[ModelChildTool],
    granted_shell: &[ShellTool],
) -> Vec<AvailableViaDelegation> {
    let granted_keys: BTreeSet<(&str, u32)> =
        granted.iter().map(|tool| (tool.kind.as_str(), tool.definition_version)).collect();
    let mut granted_names: BTreeSet<&str> = granted_shell
        .iter()
        .filter_map(|tool| tool.command.as_ref().map(|cmd| cmd.name.as_str()))
        .collect();
    if granted.iter().any(|tool| tool.kind.starts_with("browser.")) {
        granted_names.insert("browser");
    }
    let ungranted: Vec<ModelChildTool> = runtime
        .installed_tools()
        .into_iter()
        .filter(|tool| {
            tool.kind != MODEL_CHILD_KIND
                && tool.kind != BASH_KIND
                && !granted_keys.contains(&(tool.kind.as_str(), tool.definition_version))
        })
        .collect();
    let mut by_name: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for tool in runtime.shell_tools(&ungranted) {
        if let Some(command) = tool.command
            && !granted_names.contains(command.name.as_str())
        {
            by_name.entry(command.name).or_default().insert(tool.kind);
        }
    }
    if !granted_names.contains("browser") {
        let browser_kinds: BTreeSet<String> = ungranted
            .iter()
            .filter(|tool| tool.kind.starts_with("browser."))
            .map(|tool| tool.kind.clone())
            .collect();
        if !browser_kinds.is_empty() {
            by_name.insert("browser".into(), browser_kinds);
        }
    }
    by_name
        .into_iter()
        .map(|(name, kinds)| AvailableViaDelegation { name, kinds: kinds.into_iter().collect() })
        .collect()
}

/// What the shell reads from its standard input.
fn guest_request(
    command: &str,
    mounts: &[MountSpec],
    tools: &[ShellTool],
    available_via_delegation: &[AvailableViaDelegation],
    timeout_secs: u64,
    caller: EntityId,
) -> Value {
    let kinds: serde_json::Map<String, Value> =
        tools.iter().map(|tool| (tool.kind.clone(), tool.version.into())).collect();
    let commands: Vec<Value> = tools
        .iter()
        .filter_map(|tool| {
            let command = tool.command.as_ref()?;
            Some(json!({
                "name": command.name, "positional": command.positional,
                "kind": tool.kind, "version": tool.version, "input_schema": tool.input_schema,
            }))
        })
        .collect();
    json!({
        "command": command,
        "cwd": shenko_wasm::HOME_GUEST_PATH,
        "roots": mounts.iter().map(|mount| &mount.guest_path).collect::<Vec<_>>(),
        "kinds": kinds,
        "commands": commands,
        "available_via_delegation": available_via_delegation,
        "timeout_ms": timeout_secs * 1000,
        "child": caller,
    })
}

fn run_guest(
    module: &PreparedModule,
    mounts: Vec<MountSpec>,
    request: Vec<u8>,
    stream: std::net::TcpStream,
    limit: Duration,
    stop: WasiCancellation,
) -> GuestRun {
    run_guest_with_stream_limit(module, mounts, request, stream, limit, stop, MAX_STREAM_BYTES)
}

fn run_guest_with_stream_limit(
    module: &PreparedModule,
    mounts: Vec<MountSpec>,
    request: Vec<u8>,
    stream: std::net::TcpStream,
    limit: Duration,
    stop: WasiCancellation,
    max_stream_bytes: usize,
) -> GuestRun {
    let started = std::time::Instant::now();
    let stdout = BoundedOutputPipe::new(max_stream_bytes);
    let stderr = BoundedOutputPipe::new(max_stream_bytes);
    let mut command = WasiCommand::new(MemoryInputPipe::new(request), stdout.clone(), stderr.clone());
    command.arguments = vec![BASH_TOOL.into()];
    command.host_stream = Some(stream);
    command.limits = WasiResourceLimits { max_fuel: None, max_memory_bytes: Some(MAX_MEMORY_BYTES) };
    command.control =
        WasiRunControl { deadline: Some(limit), cancel: Some(stop), revocation: None };
    let run = WasmRuntime::with_mounts(mounts)
        .and_then(|mut runtime| runtime.run_prepared_module(module, command));
    let text = |pipe: &BoundedOutputPipe| String::from_utf8_lossy(&pipe.contents()).into_owned();
    let end = run.map_err(|error| format!("{error:#}"));
    GuestRun {
        end,
        stdout: text(&stdout),
        stderr: text(&stderr),
        stdout_overflow: stdout.did_overflow(),
        stderr_overflow: stderr.did_overflow(),
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

fn valid_local_wasm_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name != "."
        && name != ".."
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn read_local_wasm_binary(home_source: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let candidates: Vec<String> = if name.ends_with(".wasm") {
        vec![name.to_owned()]
    } else {
        vec![format!("{name}.wasm"), name.to_owned()]
    };
    for candidate in candidates {
        if let Some(bytes) = shenko_wasm::read_confined_file(
            home_source,
            LOCAL_BIN_SUBDIRS,
            &candidate,
            MAX_LOCAL_WASM_BYTES,
        )? {
            return Ok(Some(bytes));
        }
    }
    Ok(None)
}

struct LocalWasmRun {
    end: std::result::Result<WasiRunOutcome, String>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_truncated: bool,
    stderr_truncated: bool,
}

fn run_local_wasm_binary(
    wasm_bytes: &[u8],
    mounts: Vec<MountSpec>,
    argv: Vec<String>,
    stdin_bytes: Vec<u8>,
    limit: Duration,
    stop: WasiCancellation,
) -> LocalWasmRun {
    let stdout = BoundedOutputPipe::new(MAX_LOCAL_WASM_OUTPUT_BYTES);
    let stderr = BoundedOutputPipe::new(MAX_LOCAL_WASM_OUTPUT_BYTES);
    let mut command =
        WasiCommand::new(MemoryInputPipe::new(stdin_bytes), stdout.clone(), stderr.clone());
    command.arguments = argv;
    command.environment = vec![
        ("HOME".into(), shenko_wasm::HOME_GUEST_PATH.into()),
        ("TMPDIR".into(), "/tmp".into()),
        ("TZ".into(), "UTC".into()),
    ];
    command.limits = WasiResourceLimits { max_fuel: None, max_memory_bytes: Some(MAX_MEMORY_BYTES) };
    command.control =
        WasiRunControl { deadline: Some(limit), cancel: Some(stop), revocation: None };
    let run = WasmRuntime::with_mounts(mounts)
        .and_then(|mut runtime| runtime.run_wasi_module(wasm_bytes, command));
    let end = run.map_err(|error| format!("{error:#}"));
    LocalWasmRun {
        end,
        stdout: stdout.contents().to_vec(),
        stderr: stderr.contents().to_vec(),
        stdout_truncated: stdout.did_overflow(),
        stderr_truncated: stderr.did_overflow(),
    }
}

/// The child's result. A shell that exits by itself has done all its file
/// writes, so the effect is known even when the command failed. `expired` is
/// the time limit in seconds when it passed while the shell still ran: then the
/// shell ended because of it, whatever status the cut script left.
fn settle(
    run: GuestRun,
    expired: Option<u64>,
    answered: u64,
    images: Vec<ObjectRef>,
) -> (Value, OperationOutcome, EffectStatus) {
    let has_output = !run.stdout.is_empty() || !run.stderr.is_empty();
    let mut result = json!({
        "stdout": shorten(&run.stdout, SHOWN_STDOUT_BYTES),
        "stderr": shorten(&run.stderr, SHOWN_STDERR_BYTES),
    });
    if run.stdout_overflow {
        result["stdout_truncated"] = true.into();
    }
    if run.stderr_overflow {
        result["stderr_truncated"] = true.into();
    }
    if !images.is_empty()
        && let Ok(serialized) = serde_json::to_value(&images)
    {
        result["images"] = serialized;
    }
    let stopped = |result: &mut Value, how: String| {
        result["error"] = format!(
            "{how}; files may be partly written; {answered} tool calls had been answered"
        )
        .into();
    };
    let (outcome, effect) = match (run.end, expired) {
        (Ok(WasiRunOutcome::Exited(_)), Some(secs)) => {
            result["timed_out"] = true.into();
            result["elapsed_ms"] = run.elapsed_ms.into();
            result["partial_output"] = has_output.into();
            stopped(&mut result, format!(
                "stopped after {secs} s ({} ms elapsed); {}",
                run.elapsed_ms,
                if has_output {
                    "partial stdout/stderr preserved"
                } else {
                    "no output had been printed before timeout"
                }
            ));
            (OperationOutcome::Interrupted, EffectStatus::Partial)
        }
        (Ok(WasiRunOutcome::Exited(code)), None) => {
            result["exit_code"] = code.into();
            let outcome =
                if code == 0 { OperationOutcome::Succeeded } else { OperationOutcome::Failed };
            (outcome, EffectStatus::Complete)
        }
        (Ok(WasiRunOutcome::DeadlineExceeded), _) => {
            result["timed_out"] = true.into();
            result["elapsed_ms"] = run.elapsed_ms.into();
            result["partial_output"] = has_output.into();
            let how = if has_output {
                format!(
                    "stopped after {} ms (time limit exceeded); partial stdout/stderr preserved",
                    run.elapsed_ms
                )
            } else {
                format!(
                    "stopped inside one long step after {} ms (time limit exceeded); no output had been written",
                    run.elapsed_ms
                )
            };
            stopped(&mut result, how);
            (OperationOutcome::Interrupted, EffectStatus::Partial)
        }
        (Ok(WasiRunOutcome::Cancelled), _) => {
            result["elapsed_ms"] = run.elapsed_ms.into();
            result["partial_output"] = has_output.into();
            let how = if has_output {
                "cancelled; partial stdout/stderr preserved"
            } else {
                "cancelled; no output had been written"
            };
            stopped(&mut result, how.into());
            (OperationOutcome::Cancelled, EffectStatus::Partial)
        }
        // For example out of memory.
        (Err(reason), _) => {
            result["elapsed_ms"] = run.elapsed_ms.into();
            result["partial_output"] = has_output.into();
            stopped(&mut result, format!(
                "the shell broke down: {reason}; {}",
                if has_output {
                    "partial stdout/stderr preserved"
                } else {
                    "no output had been written"
                }
            ));
            (OperationOutcome::Failed, EffectStatus::Partial)
        }
    };
    (result, outcome, effect)
}

/// Keep the start and the end of a long text. The limit counts JSON bytes,
/// because the child reads the result as JSON.
fn shorten(text: &str, limit: usize) -> String {
    let cost = |letter: char| match letter {
        '"' | '\\' | '\n' | '\r' | '\t' => 2,
        letter if (letter as u32) < 0x20 => 6,
        letter => letter.len_utf8(),
    };
    if text.chars().map(cost).sum::<usize>() <= limit {
        return text.to_owned();
    }
    let take = |letters: &mut dyn Iterator<Item = char>, limit: usize| {
        let mut left = limit;
        letters
            .take_while(|letter| {
                let fits = cost(*letter) <= left;
                left = left.saturating_sub(cost(*letter));
                fits
            })
            .map(char::len_utf8)
            .sum::<usize>()
    };
    let head = take(&mut text.chars(), limit / 2);
    let tail = text.len() - take(&mut text.chars().rev(), limit / 2);
    format!(
        "{}\n[... {} bytes left out; write the output to a file and read parts of it ...]\n{}",
        &text[..head],
        tail - head,
        &text[tail..],
    )
}

/// The host side of the shell's tool stream.
struct Bridge<'a> {
    store: &'a Store,
    runtime: Arc<dyn ChildToolRuntime>,
    invocation: &'a NativeTaskInvocation,
    granted: &'a [ModelChildTool],
    mounts: &'a [MountSpec],
    deadline: tokio::time::Instant,
    cancellation: CancellationToken,
    /// How many tool calls the shell got an answer to.
    answered: AtomicU64,
    /// Sealed image objects produced by tools invoked during this shell run.
    images: std::sync::Mutex<Vec<ObjectRef>>,
}

impl Bridge<'_> {
    /// Answer calls one after another until the shell closes the stream.
    async fn serve(&self, stream: std::net::TcpStream) -> Result<()> {
        stream.set_nonblocking(true)?;
        let mut stream = BufReader::new(tokio::net::TcpStream::from_std(stream)?);
        for sequence in 1.. {
            let mut line = Vec::new();
            let mut bounded = (&mut stream).take(MAX_CALL_BYTES);
            let reading = bounded.read_until(b'\n', &mut line);
            let Some(read) = self.cancellation.run_until_cancelled(reading).await else {
                return Ok(());
            };
            read?;
            if line.is_empty() {
                return Ok(());
            }
            ensure!(line.ends_with(b"\n"), "a tool call line was cut or is longer than {MAX_CALL_BYTES} bytes");
            let mut counted_tool_call = false;
            let (outcome, result) = match serde_json::from_slice::<GuestRequest>(&line) {
                Ok(request) if request.id() != sequence => ("failed".into(),
                    json!({"reason": format!("the shell sent call {} as number {sequence}", request.id())})),
                Ok(GuestRequest::Tool(call)) => {
                    counted_tool_call = true;
                    self.answer(call).await
                        // The store failed; nothing says whether the tool ran. The
                        // shell reads that and goes on.
                        .unwrap_or_else(|error| ("unknown".into(), json!({"reason": format!("{error:#}")})))
                }
                Ok(GuestRequest::WasmBin(call)) => self.answer_wasm_bin(call).await
                    .unwrap_or_else(|error| ("failed".into(), json!({"exit_code": 126, "reason": format!("{error:#}")}))),
                Err(error) => ("failed".into(),
                    json!({"reason": format!("this line is not a tool call: {error}")})),
            };
            let mut answer =
                serde_json::to_vec(&json!({"id": sequence, "outcome": outcome, "result": result}))?;
            answer.push(b'\n');
            stream.get_mut().write_all(&answer).await?;
            if counted_tool_call {
                self.answered.fetch_add(1, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    /// Execute a guest-installed WASI preview1 binary from `/home/.local/bin/`
    /// under the exact same confined mounts and remaining time budget as `bash`.
    async fn answer_wasm_bin(&self, call: GuestWasmBinCall) -> Result<(String, Value)> {
        if !valid_local_wasm_name(&call.wasm_bin) {
            return Ok((
                "failed".into(),
                json!({
                    "exit_code": 126,
                    "reason": format!(
                        "invalid command name {:?}: must be a single filename under /home/.local/bin",
                        call.wasm_bin
                    )
                }),
            ));
        }
        if call.args.len() > MAX_LOCAL_WASM_ARGS
            || call.args.iter().map(String::len).sum::<usize>() > MAX_LOCAL_WASM_ARG_BYTES
            || call.args.iter().any(|arg| arg.contains('\0'))
        {
            return Ok((
                "failed".into(),
                json!({"exit_code": 126, "reason": "arguments exceed local wasm binary limits or contain NUL"}),
            ));
        }
        let stdin_bytes = match B64.decode(call.stdin_b64.as_bytes()) {
            Ok(bytes) if bytes.len() <= MAX_LOCAL_WASM_STDIN_BYTES => bytes,
            Ok(_) => {
                return Ok((
                    "failed".into(),
                    json!({"exit_code": 126, "reason": format!("stdin exceeds {} bytes", MAX_LOCAL_WASM_STDIN_BYTES)}),
                ));
            }
            Err(error) => {
                return Ok((
                    "failed".into(),
                    json!({"exit_code": 126, "reason": format!("invalid base64 stdin: {error}")}),
                ));
            }
        };
        let Some(home_mount) = self.mounts.iter().find(|m| m.guest_path == shenko_wasm::HOME_GUEST_PATH) else {
            return Ok(("failed".into(), json!({"exit_code": 126, "reason": "/home mount is unavailable"})));
        };
        let home_source = home_mount.source.clone();
        let bin_name = call.wasm_bin.clone();
        let loaded = tokio::task::spawn_blocking(move || read_local_wasm_binary(&home_source, &bin_name))
            .await
            .context("local wasm lookup thread failed")?;
        let wasm_bytes = match loaded {
            Ok(Some(bytes)) => bytes,
            Ok(None) => {
                return Ok((
                    "failed".into(),
                    json!({"exit_code": 127, "reason": format!("{}: command not found in /home/.local/bin", call.wasm_bin)}),
                ));
            }
            Err(error) => {
                return Ok((
                    "failed".into(),
                    json!({"exit_code": 126, "reason": format!("{}: {error:#}", call.wasm_bin)}),
                ));
            }
        };
        if !wasm_bytes.starts_with(WASM_MAGIC) {
            return Ok((
                "failed".into(),
                json!({
                    "exit_code": 126,
                    "reason": format!("{}: not a WebAssembly binary (missing \\0asm magic)", call.wasm_bin)
                }),
            ));
        }
        let remaining = self.deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() || self.cancellation.is_cancelled() {
            return Ok((
                "succeeded".into(),
                json!({
                    "exit_code": 124,
                    "stdout_b64": "",
                    "stderr_b64": B64.encode(format!("{}: stopped at time limit\n", call.wasm_bin)),
                    "timed_out": true
                }),
            ));
        }
        let stop = WasiCancellation::default();
        let _stop_on_drop = StopOnDrop(stop.clone());
        let mounts = self.mounts.to_vec();
        let argv: Vec<String> = std::iter::once(call.wasm_bin.clone()).chain(call.args).collect();
        let mut handle = tokio::task::spawn_blocking({
            let stop = stop.clone();
            move || run_local_wasm_binary(&wasm_bytes, mounts, argv, stdin_bytes, remaining, stop)
        });
        let run = tokio::select! {
            biased;
            _res = &mut handle => _res,
            () = self.cancellation.cancelled() => {
                stop.cancel();
                handle.await
            }
        }
        .context("local wasm execution thread failed")?;
        let stdout_b64 = B64.encode(&run.stdout);
        let stderr_b64 = B64.encode(&run.stderr);
        match run.end {
            Ok(WasiRunOutcome::Exited(code)) => Ok((
                "succeeded".into(),
                json!({
                    "exit_code": code,
                    "stdout_b64": stdout_b64,
                    "stderr_b64": stderr_b64,
                    "stdout_truncated": run.stdout_truncated,
                    "stderr_truncated": run.stderr_truncated,
                }),
            )),
            Ok(WasiRunOutcome::DeadlineExceeded) => Ok((
                "succeeded".into(),
                json!({
                    "exit_code": 124,
                    "stdout_b64": stdout_b64,
                    "stderr_b64": stderr_b64,
                    "stdout_truncated": run.stdout_truncated,
                    "stderr_truncated": run.stderr_truncated,
                    "timed_out": true,
                }),
            )),
            Ok(WasiRunOutcome::Cancelled) => Ok((
                "succeeded".into(),
                json!({
                    "exit_code": 130,
                    "stdout_b64": stdout_b64,
                    "stderr_b64": stderr_b64,
                    "stdout_truncated": run.stdout_truncated,
                    "stderr_truncated": run.stderr_truncated,
                    "cancelled": true,
                }),
            )),
            Err(reason) => Ok((
                "failed".into(),
                json!({
                    "exit_code": 126,
                    "reason": reason,
                    "stdout_b64": stdout_b64,
                    "stderr_b64": stderr_b64,
                    "stdout_truncated": run.stdout_truncated,
                    "stderr_truncated": run.stderr_truncated,
                }),
            )),
        }
    }

    async fn answer(&self, call: GuestCall) -> Result<(String, Value)> {
        let granted = self
            .granted
            .iter()
            .any(|tool| tool.kind == call.kind && tool.definition_version == call.version);
        if !granted {
            let installed = self.runtime.installed_tools();
            let mut reason = format!("this child was not granted {}:{}", call.kind, call.version);
            if let Some(tool) = installed.iter().filter(|tool| tool.kind == call.kind && tool.kind != MODEL_CHILD_KIND)
                .max_by_key(|tool| tool.definition_version == call.version)
            {
                let grant = json!({"kind":tool.kind, "definition_version":tool.definition_version});
                reason.push_str(&format!("。该能力已安装，委派 model.child 时在 tools 中加入 {grant}，通过 shell 调用还需授予 bash:1。"));
            } else {
                reason.push_str("。请核对已安装的工具和版本，委派 model.child 时在 tools 中显式授权。");
            }
            return Ok(("not_allowed".into(), json!({"reason": reason})));
        }
        // The same command line makes the same calls in the same order, so the
        // operation and the position name one call for good.
        let operation = self.invocation.operation_id.to_string();
        let task_id =
            shenko_store::derived_id("shenko.bash.tool", &[&operation, &call.id.to_string()]);
        let parent = self.store.external_task(self.invocation.task.task_id)?;
        let answer = self
            .runtime
            .call_tool(
                &ChildToolCall {
                    call_id: format!("bash:{operation}:{}", call.id),
                    task_id,
                    kind: call.kind,
                    definition_version: call.version,
                    input: call.input,
                },
                &parent,
                &self.invocation.authority,
                self.cancellation.clone(),
            )
            .await;
        answer.map(|answer| {
            if let Some(images_val) = answer
                .result
                .as_ref()
                .and_then(|res| res.pointer("/observation/images").or_else(|| res.pointer("/images")))
                && let Ok(found) = serde_json::from_value::<Vec<ObjectRef>>(images_val.clone())
                && !found.is_empty()
            {
                let mut kept = self
                    .images
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                for image in found {
                    if !kept.iter().any(|existing| existing.digest == image.digest) {
                        kept.push(image);
                    }
                }
                const MAX_BASH_IMAGES: usize = 8;
                if kept.len() > MAX_BASH_IMAGES {
                    let drop_count = kept.len() - MAX_BASH_IMAGES;
                    kept.drain(..drop_count);
                }
            }
            (answer.outcome, answer.result.unwrap_or(Value::Null))
        })
    }
}

#[async_trait]
impl NativeTaskHandler for BashHandler {
    fn joins_execution_on_cancel(&self) -> bool { true }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: BASH_KIND.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-bash/1".into(),
            authority_refs: vec!["wasm.managed_workspace.shell/v1".into()],
            prompt_section: Some(PROMPT.into()),
        })
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "The command line or script."},
                "timeout_secs": {"type": "integer", "minimum": 1, "maximum": MAX_TIMEOUT_SECS},
            },
            "required": ["command"],
            "additionalProperties": false,
        })
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![EffectContractBuilder::new(
            descriptor.implementation_ref.plugin_id,
            descriptor.implementation(),
            OPERATION,
            descriptor.definition_version,
        )
        .resource("managed_home_mounts", "mounts", ResourceAccess::ReadWrite)
        .action(EffectActionKind::Cancel)
        .idempotency(IdempotencyGuarantee::None)
        .external_effect(ExternalEffect {
            kind: "guest_file_write".into(),
            description: "the command may change files in the managed workspace; tool calls it makes are separate operations with their own effects".into(),
            reversible: false,
            compensation_possible: false,
        })
        .cancel(CancelContract {
            can_cancel_before_start: true,
            can_cancel_in_flight: true,
            cancel_confirms_stopped: true,
            may_have_partial_effect: true,
        })
        .checkpoint(CheckpointContract {
            capturable: vec!["workspace files".into()],
            excluded: vec!["shell variables, functions, working directory and /tmp".into()],
            coordinated: false,
            consistency: "files as the command left them".into(),
        })
        .lifecycle(LifecycleContract {
            on_upgrade: "a running command is not run again; its operation stays readable".into(),
            on_uninstall: "new commands are refused; a running shell is stopped and joined".into(),
            on_crash: "files may be partly written; the operation stays unknown and is not run again".into(),
            receipt_readable_after_removal: true,
        })
        .basis(GuaranteeBasis::ClaimOnly)
        .build()])
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "native.bash".into(),
            version: "1".into(),
            description: "Let a model child run bash command lines in a WASM sandbox over the managed workspace, with its granted tools as commands".into(),
            usage: Some("grant {\"kind\":\"bash\",\"definition_version\":1} in a model child's tools, together with the tools its commands should reach".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    /// A lost command line is never run again: it may have changed files and
    /// called tools. The calls it made keep their own results.
    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == OPERATION,
            "original_operation_contract_mismatch"
        );
        let attempt = self.store.external_operation_attempt(operation_id)?;
        if operation.state != OperationState::InFlight
            || attempt.dispatch_stage == AttemptDispatchStage::Ended
        {
            return Ok(operation);
        }
        // The shell lives inside this process, so it ended with the process
        // that started it. What it had already written is partial.
        record_outcome(
            &self.store,
            &operation,
            &attempt,
            OPERATION,
            &json!({"error": "the host stopped while this command ran; it was not run again. Files may be partly written, so look before you repeat it."}),
            OperationOutcome::Interrupted,
            EffectStatus::Partial,
        )
    }
}

const PROMPT: &str = "bash/v1 runs one bash command line or script in a sandbox over your workspace: \
{\"command\":\"grep -rn TODO notes | sort | head\",\"timeout_secs\":60}. timeout_secs is optional, \
1..600, default 120, and covers the time your tools take; a run that reaches it is stopped and \
returns what it had printed. The answer is {\"exit_code\":0,\"stdout\":\"...\",\"stderr\":\"...\"}; long \
output is cut in the middle, so write it to a file and read parts of it. Pipes, redirection, \
variables, quoting, loops, functions, globs and $(...) work, with ls cat head tail grep rg sed awk \
sort uniq wc cut tr find xargs diff jq tee paste seq date base64 gzip sha256sum and similar. There \
is no python, tar, trap or background job, and no network except through your tools. Your other \
tools are commands here too: `tool` alone lists them, `tool <kind> '<json input>'` calls \
one, and some have a short name of their own with --help. A tool that takes one text also reads it \
from a pipe. If you have a tool budget, each tool call and each bash call counts against it. With the \
browser tools: browser open [--profile <name>|--ephemeral] <url|/home/…> (3 tool calls; persists cookies/logins in the default profile unless --ephemeral), \
browser read, browser click <selector|--text …|--xy x,y>, \
browser hover <selector|--xy x,y>, browser drag <x1,y1> <x2,y2>, browser scroll <dy>, browser press <key>, \
browser type <selector> <text>, browser wait <selector>, browser screenshot [--out /home/…], browser downloads \
(1 each, and 1 more for the first action of a bash call), browser close (2). You have your own browser tab, \
but cookies and logins are shared \
with others. An unknown command exits with 127. Files under /home stay between calls; \
variables, cd, functions and /tmp do not. A stored object, such as a file that someone sent you, is \
the read-only file /objects/<the 64 digits of its blake3 number> in a command that writes this path. \
Recent received attachments are also mounted read-only under /inbox/ with short filenames and \
/inbox/index.json (mapping each file to its blake3 digest and /objects/<64hex> path). \
Other files of this computer are not here.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixture::store_with_subject;
    use shenko_kernel::{Supervisor, task::ShellCommand};
    use shenko_store::NativeTaskClaim;
    use shenko_subject::{NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin};
    use shenko_types::{agent::CallContext, ids::RuntimeGeneration};
    use std::sync::atomic::AtomicUsize;

    /// A tool that repeats its text and counts how often it really ran.
    struct Echo {
        store: Arc<Store>,
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl NativeTaskHandler for Echo {
        fn descriptor(&self) -> Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: "test.echo".into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: EntityId::nil(),
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "test-echo/1".into(),
                authority_refs: vec![],
                prompt_section: None,
            })
        }
        fn input_schema(&self) -> Value {
            json!({"type": "object", "required": ["text"], "properties": {
                "text": {"type": "string"}, "times": {"type": "integer"}}})
        }
        fn shell_command(&self) -> Option<ShellCommand> {
            Some(ShellCommand { name: "repeat".into(), positional: vec!["text".into()] })
        }
        async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
            let text = invocation.input["text"].as_str().context("text is missing")?;
            self.runs.fetch_add(1, Ordering::SeqCst);
            if text == "wait" {
                invocation.cancellation.cancelled().await;
                anyhow::bail!("stopped");
            }
            let input = seal(&self.store, &invocation.input, "echo-input")?;
            let (mut operation, mut attempt) = operation_parts(
                &self.store, &invocation, b"echo", EntityId::nil(), "test.echo", "echo", "echo",
                "test", input,
            )?;
            self.store.arm_external_operation(
                &invocation.task_invocation, &mut operation, &mut attempt,
            )?;
            record_outcome(
                &self.store, &operation, &attempt, "test.echo", &invocation.input,
                OperationOutcome::Succeeded, EffectStatus::None,
            )
        }
        async fn reconcile(&self, _: &TaskRecord, id: EntityId) -> Result<OperationRecord> {
            Ok(self.store.external_operation(id)?)
        }
    }

    struct Fixture {
        dir: PathBuf,
        store: Arc<Store>,
        supervisor: Supervisor,
        handler: BashHandler,
        runs: Arc<AtomicUsize>,
        child: EntityId,
        claim: NativeTaskClaim,
        invocation: NativeTaskInvocation,
    }

    /// A running model child that was granted `test.echo` and `bash`, with one
    /// claimed `bash` call.
    async fn fixture(tag: &str, max_tool_calls: u32) -> Result<Fixture> {
        let (dir, store, _, authority, root) = store_with_subject(tag)?;
        let supervisor = Supervisor::new(RuntimeGeneration::default());
        supervisor.publish_services().await?;
        supervisor
            .spawn(NativeChildPlugin, (Arc::clone(&store), RuntimeGeneration::default()))
            .await?;
        let runs = Arc::new(AtomicUsize::new(0));
        let echo: Arc<dyn NativeTaskHandler> =
            Arc::new(Echo { store: Arc::clone(&store), runs: Arc::clone(&runs) });
        supervisor.spawn(NativeTaskHandlerPlugin, echo).await?;
        let home = dir.join("home");
        std::fs::create_dir_all(&home)?;
        let mounts = vec![MountSpec::new(
            home, shenko_wasm::HOME_GUEST_PATH, shenko_wasm::MountMode::ReadWrite, true, false,
        )];
        let handler = BashHandler::new(Arc::clone(&store), mounts, dir.clone());
        let implementation = handler.descriptor()?.implementation_ref;
        let contract = json!({
            "spec": {"tools": [
                {"kind": "test.echo", "definition_version": 1},
                {"kind": BASH_KIND, "definition_version": 1},
            ]},
            "budget": {"max_total_tokens": 1, "max_steps": 1, "max_tool_calls": max_tool_calls},
        });
        let child = EntityId::new();
        let claimed = store
            .claim_child_tool_task(
                &store.external_task(root.task_id)?, child, MODEL_CHILD_KIND, 1,
                seal(&store, &contract, "child")?, implementation.clone(),
            )?
            .context("child claim")?;
        let input = json!({"command": "true"});
        let claim = store
            .claim_child_tool_task(
                &claimed.task, EntityId::new(), BASH_KIND, 1,
                seal(&store, &input, "bash")?, implementation,
            )?
            .context("bash claim")?;
        let mut context = CallContext::new_system(claim.software_generation.clone());
        context.task_id = Some(claim.task.task_id);
        context.invocation_id = Some(claim.invocation.invocation_id);
        context.controller_epoch = claim.invocation.epoch;
        let native = supervisor.context().try_service::<NativeChildService>()?;
        let invocation = NativeTaskInvocation {
            context,
            operation_id: claim.operation_id,
            task_invocation: claim.invocation.clone(),
            task: claim.task.clone(),
            authority,
            input,
            child_tools: Some(native.tool_runtime()),
            cancellation: CancellationToken::new(),
        };
        Ok(Fixture { dir, store, supervisor, handler, runs, child, claim, invocation })
    }

    impl Fixture {
        fn invocation(&self) -> NativeTaskInvocation {
            let one = &self.invocation;
            NativeTaskInvocation {
                context: one.context.clone(),
                task_invocation: one.task_invocation.clone(),
                task: one.task.clone(),
                operation_id: one.operation_id,
                authority: one.authority.clone(),
                input: one.input.clone(),
                child_tools: one.child_tools.clone(),
                cancellation: one.cancellation.clone(),
            }
        }

        async fn finish(self) -> Result<()> {
            self.supervisor.stop().await?;
            drop(self.store);
            let _ = std::fs::remove_dir_all(self.dir);
            Ok(())
        }

        /// Send calls as the shell would and return the answers.
        async fn converse(&self, calls: &[Value]) -> Result<Vec<Value>> {
            let granted = [ModelChildTool { kind: "test.echo".into(), definition_version: 1 }];
            let bridge = Bridge {
                store: &self.store,
                runtime: self.invocation.child_tools.clone().unwrap(),
                invocation: &self.invocation,
                granted: &granted,
                mounts: &self.handler.mounts,
                deadline: tokio::time::Instant::now() + Duration::from_secs(30),
                cancellation: CancellationToken::new(),
                answered: AtomicU64::new(0),
                images: std::sync::Mutex::new(Vec::new()),
            };
            let (host, shell) = shenko_wasm::host_stream_pair()?;
            let mut shell = BufReader::new(tokio::net::TcpStream::from_std(shell)?);
            let talk = async {
                let mut answers = Vec::new();
                for (index, call) in calls.iter().enumerate() {
                    let mut call = call.clone();
                    call["id"] = (index + 1).into();
                    shell.get_mut().write_all(format!("{call}\n").as_bytes()).await?;
                    let mut line = String::new();
                    shell.read_line(&mut line).await?;
                    answers.push(serde_json::from_str(&line)?);
                }
                drop(shell);
                Ok(answers)
            };
            let (served, answers) = tokio::join!(bridge.serve(host), talk);
            served?;
            answers
        }
    }

    #[tokio::test]
    async fn shell_calls_keep_the_childs_grant_budget_and_single_execution() -> Result<()> {
        // `bash` itself used one of three calls.
        let fixture = fixture("bash-bridge", 3).await?;
        let echo = |text: &str| json!({"kind": "test.echo", "version": 1, "input": {"text": text}});
        let refused = json!({"kind": "wasi.exec", "version": 2, "input": {}});
        let calls = [echo("a"), refused, echo("b"), echo("c")];
        let answers = fixture.converse(&calls).await?;
        let outcomes: Vec<_> = answers.iter().map(|answer| answer["outcome"].clone()).collect();
        assert_eq!(outcomes, ["succeeded", "not_allowed", "succeeded", "failed"]);
        assert_eq!(answers[0]["result"]["text"], "a");
        assert!(answers[3]["result"]["reason"].as_str().unwrap().contains("budget exhausted"));
        assert_eq!(fixture.runs.load(Ordering::SeqCst), 2);
        let usage = fixture.store.model_child_budget_usage(fixture.child)?;
        assert_eq!(usage.reserved_tool_calls, 3);

        // The same calls of the same operation read the recorded answers.
        assert_eq!(fixture.converse(&calls).await?, answers);
        assert_eq!(fixture.runs.load(Ordering::SeqCst), 2);
        assert_eq!(fixture.store.model_child_budget_usage(fixture.child)?, usage);
        fixture.finish().await
    }

    /// The subject's own shell calls the subject's own tools, no others.
    #[tokio::test]
    async fn the_subjects_shell_has_the_subjects_tools() -> Result<()> {
        let fixture = fixture("bash-subject", 3).await?;
        let mut invocation = fixture.invocation();
        let runtime = invocation.child_tools.clone().unwrap();
        assert!(runtime.subject_tools().is_empty(), "test.echo is not a tool of the subject");
        invocation.task = fixture.store.external_task(fixture.child)?;
        invocation.task.kind = BASH_KIND.into();
        invocation.task_invocation.software_generation = RuntimeGeneration::default();
        // Without a creating step there is neither a subject nor a grant.
        invocation.task.created_by_step_id = None;
        let refused = |prepared: std::result::Result<Prepared, PrepareError>| match prepared {
            Err(PrepareError::Refusal(reason)) => reason,
            _ => panic!("the shell must be refused"),
        };
        let reason = refused(fixture.handler.prepare(&invocation, runtime.as_ref()).await);
        assert!(reason.contains("only for the subject or a model child"), "{reason}");
        // The fixture has no shell module, so an accepted caller stops there.
        invocation.task.created_by_step_id = Some(EntityId::new());
        let reason = refused(fixture.handler.prepare(&invocation, runtime.as_ref()).await);
        assert!(!reason.contains("only for"), "{reason}");
        fixture.finish().await
    }

    #[tokio::test]
    async fn a_command_lost_with_the_host_is_settled_and_not_run_again() -> Result<()> {
        let fixture = fixture("bash-lost", 3).await?;
        // A tool that refused its input is over and does not hold the task.
        let refused = json!({"kind": "test.echo", "version": 1, "input": {}});
        let answers = fixture.converse(&[refused]).await?;
        assert_eq!(answers[0]["outcome"], "failed", "{answers:?}");
        let invocation = &fixture.invocation;
        let input = seal(&fixture.store, &invocation.input, "bash-frozen-input")?;
        let (mut operation, mut attempt) = operation_parts(
            &fixture.store, invocation, CONTRACT, BashHandler::plugin_id(), OPERATION,
            "bash.execute", "bash-result-v1", "managed_workspace", input,
        )?;
        fixture.store.arm_external_operation(
            &invocation.task_invocation, &mut operation, &mut attempt,
        )?;
        let settled =
            fixture.handler.reconcile(&invocation.task, invocation.operation_id).await?;
        assert_eq!(settled.state, OperationState::Resolved);
        assert_eq!(settled.outcome, Some(OperationOutcome::Interrupted));
        assert_eq!(settled.effect_status, EffectStatus::Partial);
        let again = fixture.handler.reconcile(&invocation.task, invocation.operation_id).await?;
        assert_eq!(serde_json::to_value(again)?, serde_json::to_value(&settled)?);
        assert!(fixture.store.complete_native_task(&fixture.claim, &settled)?.is_some());
        fixture.finish().await
    }

    #[test]
    fn a_shell_that_broke_down_has_a_partial_effect() -> Result<()> {
        // A module whose `_start` is `unreachable`.
        let module = PreparedModule::new(
            b"\0asm\x01\0\0\0\x01\x04\x01\x60\0\0\x03\x02\x01\0\x07\x0a\x01\x06_start\0\0\x0a\x05\x01\x03\0\0\x0b",
        )?;
        let (_host, guest) = shenko_wasm::host_stream_pair()?;
        let home = std::env::temp_dir().join(format!("shenko-bash-trap-{}", EntityId::new()));
        std::fs::create_dir_all(&home)?;
        let mounts = vec![MountSpec::new(
            home.clone(), shenko_wasm::HOME_GUEST_PATH, shenko_wasm::MountMode::ReadWrite, true, false,
        )];
        let limit = Duration::from_secs(10);
        let run = run_guest(&module, mounts, vec![], guest, limit, WasiCancellation::default());
        std::fs::remove_dir_all(home)?;
        let (result, outcome, effect) = settle(run, None, 0, vec![]);
        assert_eq!((outcome, effect), (OperationOutcome::Failed, EffectStatus::Partial));
        assert!(result["error"].as_str().unwrap().contains("unreachable"), "{result}");
        assert!(result.get("exit_code").is_none());
        Ok(())
    }

    #[test]
    fn long_output_keeps_both_ends_within_the_childs_limit() {
        let text = format!("start {}{} end", "\"\n".repeat(20_000), "中".repeat(20_000));
        let shown = shorten(&text, SHOWN_STDOUT_BYTES);
        assert!(shown.starts_with("start ") && shown.ends_with(" end"));
        assert!(serde_json::to_string(&shown).unwrap().len() < SHOWN_STDOUT_BYTES + 200);
        assert_eq!(shorten("short\n", SHOWN_STDOUT_BYTES), "short\n");
    }

    /// Runs the real shell module, which CI builds: build it with
    /// `crates/shenko-wasm/ports/bash-wasi/build.sh`. A missing one is a failure.
    #[tokio::test]
    async fn the_real_shell_runs_pipelines_files_and_tools() -> Result<()> {
        let path = std::env::var("SHENKO_BASH_WASM").context("SHENKO_BASH_WASM is not set")?;
        let fixture = fixture("bash-real", 20).await?;
        let module = Arc::new(PreparedModule::new(&std::fs::read(path)?)?);
        let run = async |command: &str, timeout_secs: u64| {
            let runtime = fixture.invocation.child_tools.clone().unwrap();
            let tools = vec![ModelChildTool { kind: "test.echo".into(), definition_version: 1 }];
            let objects = match OpenObjects::open(&fixture.store, command, &fixture.handler.objects) {
                Ok(objects) => objects,
                Err(_) => anyhow::bail!("the objects did not open"),
            };
            let inbox = match OpenInbox::open(
                &fixture.store,
                fixture.invocation.task.agent_id,
                &fixture.handler.inbox,
                Duration::from_secs(2 * MAX_TIMEOUT_SECS),
            ) {
                Ok(inbox) => inbox,
                Err(_) => anyhow::bail!("the inbox did not open"),
            };
            let mut mounts = fixture.handler.mounts.clone();
            mounts.extend(objects.as_ref().map(OpenObjects::mount));
            mounts.push(inbox.mount());
            let request =
                guest_request(&with_guest_paths(command, fixture.store.cas.base()), &mounts,
                    &runtime.shell_tools(&tools), &[], timeout_secs, fixture.child);
            let frozen = FrozenInput {
                command: command.into(), timeout_secs, shell: Digest::blake3(b""), mounts,
                child_task_id: Some(fixture.child), tools,
            };
            let prepared = Prepared {
                frozen, module: Arc::clone(&module), request: serde_json::to_vec(&request)?, objects, inbox: Some(inbox),
            };
            // Each command line is its own operation in real use.
            let mut invocation = fixture.invocation();
            invocation.operation_id = EntityId::new();
            fixture.handler.run_shell(&invocation, runtime, prepared).await
        };

        let (result, outcome, _) = run(
            "for n in 3 1 2; do echo \"line $n\"; done | sort > notes.txt\n\
             x=$(grep -c line notes.txt); echo \"$x 行\"; tail -1 notes.txt | awk '{print $2}'",
            30,
        ).await?;
        assert_eq!(result["stdout"], "3 行\n3\n", "{result}");
        assert_eq!(outcome, OperationOutcome::Succeeded);

        // Files stay; a tool takes arguments, flags and piped input.
        let (result, ..) = run(
            "head -1 notes.txt | repeat --times 2 | jq -c .; tool test.echo '{\"text\":\"raw\"}'; repeat; echo $?",
            30,
        ).await?;
        assert_eq!(
            result["stdout"], "{\"text\":\"line 1\",\"times\":2}\n{\"text\":\"raw\"}\n2\n", "{result}"
        );
        assert_eq!(fixture.runs.load(Ordering::SeqCst), 2);

        // The workspace itself lists its files, and an error names its file.
        let (result, ..) = run("mkdir sub; ls /home; echo /home/*.txt; grep -rc line .; ls /home/none | cat", 30).await?;
        assert_eq!(result["stdout"], "notes.txt\nsub\n/home/notes.txt\nnotes.txt:3\n", "{result}");
        assert_eq!(result["stderr"], "ls: /home/none: No such file or directory\n");

        // A stored object is a read-only file for the command that names it.
        let object = fixture.store.cas.seal_object(b"sent file", "text/plain", "test", "sent", 1)?.object;
        let number = object.digest.0.trim_start_matches("blake3:").to_owned();
        let sent = fixture.store.cas.base().join(&number[..2]).join(&number[2..4]).join(&number);
        let (result, ..) = run(
            &format!("cat {0} file://{0}; echo x > /objects/{number} || echo kept; ls /objects | wc -l", sent.display()), 30,
        ).await?;
        assert_eq!(result["stdout"], "sent filesent filekept\n1\n", "{result}");
        assert_eq!(std::fs::read_dir(&fixture.handler.objects)?.count(), 0);

        let (result, outcome, _) = run("nosuch", 30).await?;
        assert_eq!((result["exit_code"].as_i64(), outcome), (Some(127), OperationOutcome::Failed));
        assert!(result["stderr"].as_str().unwrap().contains("repeat, tool"), "{result}");

        // The time limit keeps what was printed, in a loop and in a tool call.
        let stopped = (OperationOutcome::Interrupted, EffectStatus::Partial);
        let (result, outcome, effect) = run("echo a; while true; do :; done", 2).await?;
        assert_eq!((result["stdout"].as_str(), outcome, effect), (Some("a\n"), stopped.0, stopped.1));
        let (result, outcome, effect) =
            run("for t in one wait never; do repeat $t; done", 2).await?;
        assert_eq!((outcome, effect), stopped, "{result}");
        assert_eq!(result["stdout"], "{\n  \"text\": \"one\"\n}\n", "{result}");
        assert!(result["error"].as_str().unwrap().contains("2 tool calls"), "{result}");

        // awk: BEGIN-only without stdin returns immediately; -f, --version, -W version,
        // and bitwise builtins (and/or/xor/lshift/rshift) work cleanly.
        let (result, outcome, _) = run("awk 'BEGIN { print 1+2 }'", 10).await?;
        assert_eq!((outcome, result["stdout"].as_str()), (OperationOutcome::Succeeded, Some("3\n")), "{result}");

        let (result, outcome, _) = run(
            "cat > /home/prog.awk <<'EOF'\nBEGIN { print and(255, 15), or(240, 15), xor(255, 15), lshift(1, 31), rshift(256, 4), and(15, 10, 12) }\n{ print NR \":\" $1 }\nEOF\n\
             printf 'alpha\\nbeta\\n' | awk -f /home/prog.awk\n\
             awk --version >/dev/null && awk -W version >/dev/null && echo ver-ok",
            10,
        ).await?;
        assert_eq!(outcome, OperationOutcome::Succeeded, "{result}");
        assert_eq!(
            result["stdout"],
            "15 255 240 2147483648 16 8\n1:alpha\n2:beta\nver-ok\n",
            "{result}"
        );

        // Long-running awk script hitting timeout preserves both prior stdout and awk's own output.
        let (result, outcome, effect) = run(
            "echo pre-awk; awk 'BEGIN { print \"in-awk\"; while (1) { i++ } }'",
            2,
        ).await?;
        assert_eq!((outcome, effect), stopped, "{result}");
        assert_eq!(result["timed_out"], true, "{result}");
        assert_eq!(result["partial_output"], true, "{result}");
        assert_eq!(result["stdout"], "pre-awk\nin-awk\n", "{result}");

        fixture.finish().await
    }

    /// When a WASI guest writes stdout/stderr and then hits `DeadlineExceeded`,
    /// the host preserves the already-written bounded output alongside timeout metadata.
    #[test]
    fn deadline_exceeded_preserves_partial_stdout_stderr_and_enforces_bound() -> Result<()> {
        // WASI preview1 module that writes to stdout and stderr, then loops until DeadlineExceeded.
        let wat = r#"
            (module
              (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 16) "before-timeout\n")
              (data (i32.const 64) "err-before-timeout\n")
              (func (export "_start")
                ;; iov for stdout: ptr=16, len=15
                (i32.store (i32.const 0) (i32.const 16))
                (i32.store (i32.const 4) (i32.const 15))
                (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
                ;; iov for stderr: ptr=64, len=19
                (i32.store (i32.const 0) (i32.const 64))
                (i32.store (i32.const 4) (i32.const 19))
                (drop (call $fd_write (i32.const 2) (i32.const 0) (i32.const 1) (i32.const 8)))
                ;; spin forever until host deadline interrupts
                (loop $spin (br $spin))))
        "#;
        let module = PreparedModule::new(wat.as_bytes())?;
        let (_host, guest) = shenko_wasm::host_stream_pair()?;
        let home = std::env::temp_dir().join(format!("shenko-bash-deadline-{}", EntityId::new()));
        std::fs::create_dir_all(&home)?;
        let mounts = vec![MountSpec::new(
            home.clone(), shenko_wasm::HOME_GUEST_PATH, shenko_wasm::MountMode::ReadWrite, true, false,
        )];
        let run = run_guest(&module, mounts.clone(), vec![], guest, Duration::from_millis(120), WasiCancellation::default());
        assert_eq!(run.end, Ok(WasiRunOutcome::DeadlineExceeded));
        let (result, outcome, effect) = settle(run, None, 0, vec![]);
        assert_eq!((outcome, effect), (OperationOutcome::Interrupted, EffectStatus::Partial));
        assert_eq!(result["stdout"], "before-timeout\n", "{result}");
        assert_eq!(result["stderr"], "err-before-timeout\n", "{result}");
        assert_eq!(result["timed_out"], true, "{result}");
        assert_eq!(result["partial_output"], true, "{result}");
        assert!(result["elapsed_ms"].as_u64().unwrap_or(0) >= 80, "{result}");
        assert!(result["error"].as_str().unwrap().contains("partial stdout/stderr preserved"), "{result}");

        // A runaway print loop stays strictly bounded by BoundedOutputPipe and never OOMs.
        let runaway_wat = r#"
            (module
              (import "wasi_snapshot_preview1" "fd_write"
                (func $fd_write (param i32 i32 i32 i32) (result i32)))
              (memory (export "memory") 1)
              (data (i32.const 16) "0123456789abcdef")
              (func (export "_start")
                (i32.store (i32.const 0) (i32.const 16))
                (i32.store (i32.const 4) (i32.const 16))
                (loop $spam
                  (drop (call $fd_write (i32.const 1) (i32.const 0) (i32.const 1) (i32.const 8)))
                  (br $spam))))
        "#;
        let runaway = PreparedModule::new(runaway_wat.as_bytes())?;
        let (_host2, guest2) = shenko_wasm::host_stream_pair()?;
        let run2 = run_guest_with_stream_limit(
            &runaway, mounts, vec![], guest2, Duration::from_millis(120), WasiCancellation::default(), 64,
        );
        std::fs::remove_dir_all(home)?;
        assert_eq!(run2.end, Ok(WasiRunOutcome::DeadlineExceeded));
        assert!(run2.stdout.len() <= 64, "output must remain bounded: len={}", run2.stdout.len());
        assert!(run2.stdout_overflow, "overflow flag must record rejected runaway writes");
        let (result2, outcome2, effect2) = settle(run2, None, 0, vec![]);
        assert_eq!((outcome2, effect2), (OperationOutcome::Interrupted, EffectStatus::Partial));
        assert_eq!(result2["stdout_truncated"], true, "{result2}");
        assert_eq!(result2["timed_out"], true, "{result2}");
        assert_eq!(result2["partial_output"], true, "{result2}");
        Ok(())
    }

    /// Minimal stub handler for testing installed-but-ungranted discovery without
    /// pulling in the full browser subsystem.
    struct StubBrowserTool {
        kind: &'static str,
        runs: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl NativeTaskHandler for StubBrowserTool {
        fn descriptor(&self) -> Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: self.kind.into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: EntityId::derived("stub-browser", self.kind.as_bytes()),
                    artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                    registry_revision: 0,
                },
                role_revision: "stub-browser/1".into(),
                authority_refs: vec![],
                prompt_section: None,
            })
        }
        async fn execute(&self, _: NativeTaskInvocation) -> Result<OperationRecord> {
            self.runs.fetch_add(1, Ordering::SeqCst);
            Err(anyhow::anyhow!("stub browser tool must not be executed"))
        }
        async fn reconcile(&self, _: &TaskRecord, _: EntityId) -> Result<OperationRecord> {
            Err(anyhow::anyhow!("unused"))
        }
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

    /// Valid WASI preview1 binary that prints `"hello <argv[1]>\n"` to stdout.
    fn test_wasi_hello_argv_module() -> Vec<u8> {
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        // Types: 0=(i32,i32)->i32, 1=(i32,i32,i32,i32)->i32, 2=()->()
        let types = vec![
            3,
            0x60, 2, 0x7f, 0x7f, 1, 0x7f,
            0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f,
            0x60, 0, 0,
        ];
        encode_wasm_section(1, &types, &mut wasm);

        let mut imports = vec![3];
        for (name, ty) in [("args_sizes_get", 0u8), ("args_get", 0), ("fd_write", 1)] {
            encode_wasm_str("wasi_snapshot_preview1", &mut imports);
            encode_wasm_str(name, &mut imports);
            imports.extend_from_slice(&[0x00, ty]);
        }
        encode_wasm_section(2, &imports, &mut wasm);
        encode_wasm_section(3, &[1, 2], &mut wasm);
        encode_wasm_section(5, &[1, 0x00, 1], &mut wasm);

        let mut exports = vec![2];
        encode_wasm_str("memory", &mut exports);
        exports.extend_from_slice(&[0x02, 0]);
        encode_wasm_str("_start", &mut exports);
        exports.extend_from_slice(&[0x00, 3]);
        encode_wasm_section(7, &exports, &mut wasm);

        // Locals: 2 x i32 (0 = ptr, 1 = len).
        let mut body = vec![1, 2, 0x7f];
        // args_sizes_get(16, 20)
        body.extend_from_slice(&[0x41, 16, 0x41, 20, 0x10, 0, 0x1a]);
        // args_get(256, 512)
        body.extend_from_slice(&[0x41, 0x80, 0x02, 0x41, 0x80, 0x04, 0x10, 1, 0x1a]);
        // if i32.load(16) >= 2 { ptr = i32.load(260); len = strlen(ptr); }
        body.extend_from_slice(&[
            0x41, 16, 0x28, 2, 0, 0x41, 2, 0x4d, // i32.ge_u
            0x04, 0x40, // if
            0x41, 0x84, 0x02, 0x28, 2, 0, 0x21, 0, // local.set 0 (i32.load(260))
            0x02, 0x40, // block
            0x03, 0x40, // loop
            0x20, 0, 0x20, 1, 0x6a, 0x2d, 0, 0, 0x45, // i32.eqz(i32.load8_u(ptr + len))
            0x0d, 1, // br_if 1 (break block)
            0x20, 1, 0x41, 1, 0x6a, 0x21, 1, // len += 1
            0x0c, 0, // br 0 (continue loop)
            0x0b, // end loop
            0x0b, // end block
            0x0b, // end if
        ]);
        // iov[0] = {0, 6} ("hello "), iov[1] = {ptr, len}, iov[2] = {6, 1} ("\n") at addr 64
        body.extend_from_slice(&[
            0x41, 0xc0, 0x00, 0x41, 0, 0x36, 2, 0, // [64] = 0
            0x41, 0xc4, 0x00, 0x41, 6, 0x36, 2, 0, // [68] = 6
            0x41, 0xc8, 0x00, 0x20, 0, 0x36, 2, 0, // [72] = ptr
            0x41, 0xcc, 0x00, 0x20, 1, 0x36, 2, 0, // [76] = len
            0x41, 0xd0, 0x00, 0x41, 6, 0x36, 2, 0, // [80] = 6
            0x41, 0xd4, 0x00, 0x41, 1, 0x36, 2, 0, // [84] = 1
        ]);
        // fd_write(1, 64, 3, 32)
        body.extend_from_slice(&[0x41, 1, 0x41, 0xc0, 0x00, 0x41, 3, 0x41, 32, 0x10, 2, 0x1a, 0x0b]);

        let mut code = vec![1];
        encode_leb_u32(body.len() as u32, &mut code);
        code.extend_from_slice(&body);
        encode_wasm_section(10, &code, &mut wasm);

        let payload = b"hello \n";
        let mut data = vec![1, 0x00, 0x41, 0, 0x0b];
        encode_leb_u32(payload.len() as u32, &mut data);
        data.extend_from_slice(payload);
        encode_wasm_section(11, &data, &mut wasm);
        wasm
    }

    /// Valid WASI preview1 binary that loops forever (tests timeout enforcement).
    fn test_wasi_spin_module() -> Vec<u8> {
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        encode_wasm_section(1, &[1, 0x60, 0, 0], &mut wasm);
        encode_wasm_section(3, &[1, 0], &mut wasm);
        encode_wasm_section(5, &[1, 0x00, 1], &mut wasm);
        let mut exports = vec![2];
        encode_wasm_str("memory", &mut exports);
        exports.extend_from_slice(&[0x02, 0]);
        encode_wasm_str("_start", &mut exports);
        exports.extend_from_slice(&[0x00, 0]);
        encode_wasm_section(7, &exports, &mut wasm);
        // local_count=0, loop, br 0, end, end
        encode_wasm_section(10, &[1, 6, 0, 0x03, 0x40, 0x0c, 0, 0x0b, 0x0b], &mut wasm);
        wasm
    }

    /// Valid WASI preview1 binary that writes > MAX_LOCAL_WASM_OUTPUT_BYTES to stdout.
    fn test_wasi_flood_module() -> Vec<u8> {
        let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        encode_wasm_section(
            1,
            &[2, 0x60, 4, 0x7f, 0x7f, 0x7f, 0x7f, 1, 0x7f, 0x60, 0, 0],
            &mut wasm,
        );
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

        // Write 4096 bytes x 600 iterations = 2.4 MiB (> 2 MiB pipe cap).
        let mut body = vec![1, 1, 0x7f]; // local 0: counter
        body.extend_from_slice(&[
            0x41, 0xd8, 0x04, 0x21, 0, // local.set 0 = 600
            0x03, 0x40, // loop
            0x41, 1, 0x41, 0, 0x41, 1, 0x41, 8, 0x10, 0, 0x1a, // fd_write(1, 0, 1, 8)
            0x20, 0, 0x41, 1, 0x6b, 0x22, 0, // local.tee 0 (counter - 1)
            0x0d, 0, // br_if 0
            0x0b, // end loop
            0x0b, // end func
        ]);
        let mut code = vec![1];
        encode_leb_u32(body.len() as u32, &mut code);
        code.extend_from_slice(&body);
        encode_wasm_section(10, &code, &mut wasm);

        let mut data_bytes = Vec::with_capacity(16 + 4096);
        data_bytes.extend_from_slice(&16u32.to_le_bytes());
        data_bytes.extend_from_slice(&4096u32.to_le_bytes());
        data_bytes.extend_from_slice(&[0u8; 8]);
        data_bytes.extend_from_slice(&[b'A'; 4096]);
        let mut data = vec![1, 0x00, 0x41, 0, 0x0b];
        encode_leb_u32(data_bytes.len() as u32, &mut data);
        data.extend_from_slice(&data_bytes);
        encode_wasm_section(11, &data, &mut wasm);
        wasm
    }

    #[test]
    fn builtin_read_tools_expose_valid_unique_shell_commands() -> Result<()> {
        let (dir, store, _, _, _) = store_with_subject("bash-builtin-cmds")?;
        let node = Arc::new(Mutex::new(shenko_node::Node::open(&dir.join("node"))?));
        let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
        let knowledge = Arc::new(shenko_awareness_core::SelfKnowledgeProvider::new("test", "test"));
        let handlers: Vec<(&str, Box<dyn NativeTaskHandler>)> = vec![
            ("history", Box::new(crate::history_task::HistoryHandler::new(Arc::clone(&store)))),
            ("memory", Box::new(crate::memory_task::MemoryHandler::new(Arc::clone(&store)))),
            ("cognition", Box::new(crate::cognition_query::CognitionQueryHandler::list(Arc::clone(&store), Arc::clone(&catalog)))),
            ("cognition-evidence", Box::new(crate::cognition_query::CognitionQueryHandler::evidence(Arc::clone(&store), Arc::clone(&catalog)))),
            ("cognition-read", Box::new(crate::cognition_task::CognitionReadHandler::new(Arc::clone(&store), catalog))),
            ("errors", Box::new(crate::runtime_error::ErrorsReadHandler::new(Arc::clone(&store)))),
            ("issues", Box::new(crate::runtime_error::IssueSubmitHandler::new(Arc::clone(&store), dir.join("issues")))),
            ("self-knowledge", Box::new(crate::self_knowledge_task::SelfKnowledgeHandler::new(Arc::clone(&store), knowledge))),
        ];
        let mut seen = BTreeSet::new();
        for (expected, handler) in handlers {
            let cmd = handler.shell_command().with_context(|| format!("missing shell_command for {expected}"))?;
            assert_eq!(cmd.name, expected);
            cmd.validate()?;
            assert!(seen.insert(cmd.name), "duplicate shell command {expected}");
        }
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
        Ok(())
    }

    #[tokio::test]
    async fn ungranted_installed_commands_report_honest_delegation_hints() -> Result<()> {
        let path = std::env::var("SHENKO_BASH_WASM").context("SHENKO_BASH_WASM is not set")?;
        let fixture = fixture("bash-ungranted-hints", 10).await?;
        let browser_runs = Arc::new(AtomicUsize::new(0));
        for kind in ["browser.session", "browser.page"] {
            let stub: Arc<dyn NativeTaskHandler> =
                Arc::new(StubBrowserTool { kind, runs: Arc::clone(&browser_runs) });
            fixture.supervisor.spawn(NativeTaskHandlerPlugin, stub).await?;
        }
        let runtime = fixture.invocation.child_tools.clone().context("child_tools")?;
        let granted = vec![ModelChildTool { kind: "test.echo".into(), definition_version: 1 }];
        let granted_shell = runtime.shell_tools(&granted);
        let hints = available_via_delegation(runtime.as_ref(), &granted, &granted_shell);
        assert_eq!(
            hints,
            vec![AvailableViaDelegation {
                name: "browser".into(),
                kinds: vec!["browser.page".into(), "browser.session".into()],
            }]
        );

        let module = Arc::new(PreparedModule::new(&std::fs::read(path)?)?);
        let mounts = fixture.handler.mounts.clone();
        let request = guest_request(
            "browser open https://example.com",
            &mounts,
            &granted_shell,
            &hints,
            30,
            fixture.child,
        );
        let prepared = Prepared {
            frozen: FrozenInput {
                command: "browser open https://example.com".into(),
                timeout_secs: 30,
                shell: Digest::blake3(b""),
                mounts,
                child_task_id: Some(fixture.child),
                tools: granted,
            },
            module,
            request: serde_json::to_vec(&request)?,
            objects: None,
            inbox: None,
        };
        let mut invocation = fixture.invocation();
        invocation.operation_id = EntityId::new();
        let (result, outcome, _) = fixture.handler.run_shell(&invocation, runtime, prepared).await?;
        assert_eq!((result["exit_code"].as_i64(), outcome), (Some(127), OperationOutcome::Failed));
        let stderr = result["stderr"].as_str().context("stderr string")?;
        assert!(
            stderr.contains("browser is installed on this node (browser.*: browser.page, browser.session) but not granted to this shell; grant those tools to a model child to use it."),
            "{stderr}"
        );
        assert_eq!(browser_runs.load(Ordering::SeqCst), 0);
        fixture.finish().await
    }

    #[tokio::test]
    async fn local_bin_wasm_executes_on_path_and_enforces_sandbox_bounds() -> Result<()> {
        let path = std::env::var("SHENKO_BASH_WASM").context("SHENKO_BASH_WASM is not set")?;
        let fixture = fixture("bash-local-wasm-path", 10).await?;
        let home = fixture.handler.mounts[0].source.clone();
        let bin_dir = home.join(".local").join("bin");
        std::fs::create_dir_all(&bin_dir)?;
        let hello_wasm = test_wasi_hello_argv_module();
        std::fs::write(bin_dir.join("hello.wasm"), &hello_wasm)?;
        std::fs::write(bin_dir.join("bare"), &hello_wasm)?;
        std::fs::write(bin_dir.join("notwasm"), b"plain text, not wasm")?;
        std::fs::write(bin_dir.join("spin.wasm"), test_wasi_spin_module())?;
        #[cfg(unix)]
        {
            let outside = fixture.dir.join("outside.wasm");
            std::fs::write(&outside, &hello_wasm)?;
            std::os::unix::fs::symlink(&outside, bin_dir.join("escape.wasm"))?;
        }

        // Direct bridge confinement checks: path traversal, symlink escape, non-wasm.
        let bridge_answers = fixture
            .converse(&[
                json!({"wasm_bin": "../outside.wasm", "args": [], "stdin_b64": ""}),
                json!({"wasm_bin": "notwasm", "args": [], "stdin_b64": ""}),
                #[cfg(unix)]
                json!({"wasm_bin": "escape.wasm", "args": [], "stdin_b64": ""}),
            ])
            .await?;
        assert_eq!(bridge_answers[0]["outcome"], "failed", "{bridge_answers:?}");
        assert_eq!(bridge_answers[0]["result"]["exit_code"], 126);
        assert_eq!(bridge_answers[1]["outcome"], "failed", "{bridge_answers:?}");
        assert_eq!(bridge_answers[1]["result"]["exit_code"], 126);
        #[cfg(unix)]
        {
            assert_eq!(bridge_answers[2]["outcome"], "failed", "{bridge_answers:?}");
            assert_eq!(bridge_answers[2]["result"]["exit_code"], 126);
        }

        // Bounded output cap check.
        let flood = run_local_wasm_binary(
            &test_wasi_flood_module(),
            fixture.handler.mounts.clone(),
            vec!["flood".into()],
            vec![],
            Duration::from_secs(10),
            WasiCancellation::default(),
        );
        assert!(flood.stdout_truncated, "expected stdout cap overflow");
        assert!(flood.stdout.len() <= MAX_LOCAL_WASM_OUTPUT_BYTES);

        // End-to-end invocation inside real bash.wasm via $PATH (`hello arg1` and `bare arg2`).
        let module = Arc::new(PreparedModule::new(&std::fs::read(path)?)?);
        let run = async |command: &str, timeout_secs: u64| {
            let runtime = fixture.invocation.child_tools.clone().context("child_tools")?;
            let tools = vec![ModelChildTool { kind: "test.echo".into(), definition_version: 1 }];
            let mounts = fixture.handler.mounts.clone();
            let request = guest_request(
                command,
                &mounts,
                &runtime.shell_tools(&tools),
                &[],
                timeout_secs,
                fixture.child,
            );
            let prepared = Prepared {
                frozen: FrozenInput {
                    command: command.into(),
                    timeout_secs,
                    shell: Digest::blake3(b""),
                    mounts,
                    child_task_id: Some(fixture.child),
                    tools,
                },
                module: Arc::clone(&module),
                request: serde_json::to_vec(&request)?,
                objects: None,
                inbox: None,
            };
            let mut invocation = fixture.invocation();
            invocation.operation_id = EntityId::new();
            fixture.handler.run_shell(&invocation, runtime, prepared).await
        };

        let (result, outcome, _) = run("hello arg1 && bare arg2 | tr a-z A-Z", 30).await?;
        assert_eq!(outcome, OperationOutcome::Succeeded, "{result}");
        assert_eq!(result["stdout"], "hello arg1\nHELLO ARG2\n", "{result}");

        // Timeout bound check: spinning local wasm stops within bash timeout.
        let (result, outcome, _) = run("spin", 2).await?;
        assert_ne!(outcome, OperationOutcome::Succeeded, "{result}");
        fixture.finish().await
    }

    #[tokio::test]
    async fn bash_wasi_large_redirection_sed_inplace_and_not_allowed_hint() -> Result<()> {
        let fixture = fixture("bash-redir-sed-hint", 3).await?;
        // 1. `not_allowed` on an installed but ungranted capability returns an actionable delegation hint.
        let bridge = Bridge {
            store: &fixture.store,
            runtime: fixture.invocation.child_tools.clone().unwrap(),
            invocation: &fixture.invocation,
            granted: &[],
            mounts: &fixture.handler.mounts,
            deadline: tokio::time::Instant::now() + Duration::from_secs(30),
            cancellation: CancellationToken::new(),
            answered: AtomicU64::new(0),
            images: std::sync::Mutex::new(Vec::new()),
        };
        let (outcome, payload) = bridge
            .answer(GuestCall {
                id: 1,
                kind: "test.echo".into(),
                version: 1,
                input: json!({"text": "hi"}),
            })
            .await?;
        assert_eq!(outcome, "not_allowed");
        let reason = payload["reason"].as_str().unwrap_or_default();
        assert!(
            reason.contains("model.child") && reason.contains("test.echo"),
            "expected actionable model.child delegation hint, got: {reason}"
        );

        // 2. End-to-end inside real bash.wasm (when SHENKO_BASH_WASM is set, as in CI):
        //    (a) >8MB cumulative file & /dev/null redirections succeed without maxOutputSize exit 126;
        //    (b) `sed -i -E` with ERE address regex and BSD `sed -i ""` persist cleanly across runs.
        if let Ok(path) = std::env::var("SHENKO_BASH_WASM") {
            let module = Arc::new(PreparedModule::new(&std::fs::read(path)?)?);
            let run = async |command: &str, timeout_secs: u64| {
                let runtime = fixture.invocation.child_tools.clone().context("child_tools")?;
                let tools = vec![ModelChildTool { kind: "test.echo".into(), definition_version: 1 }];
                let mounts = fixture.handler.mounts.clone();
                let request = guest_request(
                    command,
                    &mounts,
                    &runtime.shell_tools(&tools),
                    &[],
                    timeout_secs,
                    fixture.child,
                );
                let prepared = Prepared {
                    frozen: FrozenInput {
                        command: command.into(),
                        timeout_secs,
                        shell: Digest::blake3(b""),
                        mounts,
                        child_task_id: Some(fixture.child),
                        tools,
                    },
                    module: Arc::clone(&module),
                    request: serde_json::to_vec(&request)?,
                    objects: None,
                    inbox: None,
                };
                let mut invocation = fixture.invocation();
                invocation.operation_id = EntityId::new();
                fixture.handler.run_shell(&invocation, runtime, prepared).await
            };

            let (redir_res, redir_outcome, _) = run(
                "chunk=$(printf '%0102400d' 0); for i in $(seq 1 90); do printf '%s' \"$chunk\" > /home/big.tmp; done; printf '%s' \"$chunk\" > /dev/null; rm -f /home/big.tmp; echo REDIR_OK",
                60,
            )
            .await?;
            assert_eq!(redir_outcome, OperationOutcome::Succeeded, "{redir_res}");
            assert_eq!(redir_res["stdout"], "REDIR_OK\n", "{redir_res}");

            std::fs::write(
                fixture.dir.join("home/edit.sh"),
                "HAIRC=(#FFD54F #E8A24C)\necho \"${HAIRC[0]} old_val\"\n",
            )?;
            let (sed_res, sed_outcome, _) = run(
                r##"sed -i -E '/^(HAIRC|SKINC)=/ s/#([0-9A-Fa-f]{6})/"#\1"/g' /home/edit.sh && sed -i "" 's/old_val/new_val/' /home/edit.sh && bash /home/edit.sh"##,
                30,
            )
            .await?;
            assert_eq!(sed_outcome, OperationOutcome::Succeeded, "{sed_res}");
            assert_eq!(sed_res["stdout"], "#FFD54F new_val\n", "{sed_res}");

            let (verify_res, verify_outcome, _) = run("bash /home/edit.sh", 30).await?;
            assert_eq!(verify_outcome, OperationOutcome::Succeeded, "{verify_res}");
            assert_eq!(verify_res["stdout"], "#FFD54F new_val\n", "{verify_res}");
        }
        fixture.finish().await
    }
}
