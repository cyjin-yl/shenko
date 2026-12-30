//! Tool plugins with a real process, Node, Store and native runtime.
#![cfg(target_os = "linux")]

use std::{path::{Path, PathBuf}, sync::Arc, time::{Duration, Instant}};

use anyhow::{Context as _, Result, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
use shenko_compat::package;
use shenko_compat_mcp::plugin_host::{RunningPlugins, watch_plugins};
use shenko_kernel::{Supervisor, task::{ChildToolCall, ChildToolOutcome}};
use shenko_node::Node;
use shenko_store::Store;
use shenko_subject::{NativeChildPlugin, NativeChildService};
use shenko_types::{lens::PluginLenses as _, channel::Senses, commit::CommitRef, ids::*, operation::{AuthorityRef, EffectStatus}, subject::*, task::TaskRecord};
use tokio_util::sync::CancellationToken;

/// An MCP server with one thread per call.
const SERVER: &str = r#"
import json, os, subprocess, sys, threading, time
data = os.environ["SHENKO_PLUGIN_DATA"]
with open(os.path.join(data, "starts"), "a") as log: log.write(f"{os.getpid()}\n")
print("fixture started", file=sys.stderr, flush=True)
lock = threading.Lock()
def send(message):
    with lock:
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", **message}) + "\n"); sys.stdout.flush()
def call(id, args):
    if "locale" in args: return send({"id": id, "result": {"content": [], "structuredContent": {"nodes": [args["locale"]]}}})
    do = args.get("do", "film")
    if do == "crash": os._exit(3)
    if do == "silent": return
    if do.startswith("sleep"): time.sleep(float(do.split()[1]))
    text = f"{VERSION} {os.getpid()}"
    if do == "spawn": text = str(subprocess.Popen(["/bin/sleep", "600"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL).pid)
    if do == "huge": text = "[" * (5 << 20)
    result = {"content": [{"type": "text", "text": text}]}
    if do == "film":
        with open(args["source"], "rb") as file: result["content"][0]["text"] = file.read().decode()
        result["content"] += [{"type": "image", "mimeType": "image/png", "data": "AAEC", "_meta": {"shenko/seconds": at}} for at in (0.5, 1.5)]
    if do == "structured": result["structuredContent"] = {"rows": [1, 2]}
    if do == "unsure":
        answer = {"error": "still pending", "operation": {"id": "op-1"}, "outcome": "unknown"}
        result = {"content": [{"type": "text", "text": json.dumps(answer)}], "structuredContent": answer, "isError": True}
    send({"result": result, "id": id})
for line in sys.stdin:
    message = json.loads(line)
    method, id = message.get("method"), message.get("id")
    if method == "initialize":
        send({"id": id, "result": {"protocolVersion": message["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "fixture", "version": VERSION}}})
    elif method == "tools/list":
        send({"id": id, "result": {"tools": [{"name": name, "inputSchema": {"type": "object"}} for name in ("act", "page")]}})
    elif method == "tools/call":
        threading.Thread(target=call, args=(id, message["params"]["arguments"]), daemon=True).start()
"#;

fn write_package(root: &Path, version: &str, tool_version: u32) -> Result<PathBuf> {
    let source = root.join(format!("source-{version}"));
    std::fs::create_dir_all(&source)?;
    std::fs::write(source.join("server.py"), format!("VERSION = {version:?}\n{SERVER}"))?;
    let tool = |kind: &str, effect: &str, limit: u32| json!({"kind": kind, "version": tool_version, "mcp_tool": "act",
        "description": "Input {\"do\":\"...\",\"source\":\"blake3:...\"}.", "effect": effect, "timeout_secs": limit,
        "input_schema": {"type": "object", "properties": {"do": {"type": "string"}, "source": {"type": "string", "format": "shenko-object"}}, "required": [if kind == "fixture.look" { "source" } else { "do" }]}});
    std::fs::write(source.join("plugin.json"), serde_json::to_vec(&json!({
        "schema": "shenko.plugin.v1", "id": "fixture", "version": version, "description": "test plugin",
        "run": {"program": "/usr/bin/python3", "args": ["-I", "server.py"], "env": ["PATH"]},
        "tools": [tool("fixture.read", "none", 4), tool("fixture.write", "external", 2), tool("fixture.look", "none", 4)],
        "provides": {"senses": [{"tool": "fixture.look", "media": ["video/*", "image/gif"]}], "lens": {"title": "Fixture", "mcp_tool": "page"}},
    }))?)?;
    Ok(source)
}

fn initialize(store: &Store) -> Result<(EntityId, AuthorityRef)> {
    let (agent, genesis_id, first_id) = (EntityId::new(), EntityId::new(), EntityId::new());
    let ledger_id = store.ledger.ledger_id();
    let zero = CommitRef::new(ledger_id, LedgerSeq::ZERO);
    let object = store.cas.seal_object(b"plugin host fixture", "text/plain", "fixture", "raw", 1)?.object;
    let genesis = SubjectGenesis { genesis_id, subject_id: agent, bootstrap_id: EntityId::new(), launch_id: EntityId::new(),
        seed_manifest_ref: object.clone(), initial_profile_ref: object.clone(), home_manifest_ref: object.clone(),
        bootstrap_event_ref: object.clone(), created_commit: zero };
    let head = SubjectBranchHead { branch_origin: None, agent_id: agent, branch_id: BranchId::new(), subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1), software_generation: RuntimeGeneration("plugin-host".into()),
        genesis_ref: GenesisRef { ledger_id, genesis_id }, committed_step_no: 0, committed_step_id: None, committed_at: zero,
        next_step_id: first_id, mode: SubjectMode::Active, mode_reason_ref: None, record_revision: RecordRevision(0) };
    let first = SubjectStep { step_id: first_id, branch_id: head.branch_id.clone(), step_no: 1, expected_parent_commit: zero,
        controller_epoch: head.controller_epoch, software_generation: head.software_generation.clone(), state: SubjectStepState::Planned,
        input_plan_ref: None, context_revision: None, active_request_id: None, active_attempt_id: None, model_result_ref: None,
        model_outcome_ref: None, decision_ref: None, commit_ref: None, retry_reason_ref: None, record_revision: RecordRevision(0),
        created_by_step_id: None };
    let root = TaskRecord::subject_root(head.subject_root_task_id, agent, object, zero);
    store.initialize_genesis(&genesis, &head, &first, &root)?;
    store.start_subject_dispatcher()?;
    Ok((root.task_id, AuthorityRef { delegation_id: root.task_id, delegation_revision: RecordRevision(0), decision_ref: genesis_id }))
}

struct Fixture {
    root: tempfile::TempDir,
    senses: Senses,
    plugins: Arc<RunningPlugins>,
    store: Arc<Store>,
    children: Arc<NativeChildService>,
    parent: EntityId,
    authority: AuthorityRef,
    cancel: CancellationToken,
    watcher: tokio::task::JoinHandle<()>,
    _supervisor: Supervisor,
}

impl Fixture {
    async fn start() -> Result<Self> {
        Self::start_in(tempfile::tempdir()?).await
    }

    async fn start_in(root: tempfile::TempDir) -> Result<Self> {
        let store = Arc::new(Store::open(root.path().join("shenko.db"), root.path().join("cas"))?);
        let (parent, authority) = initialize(&store)?;
        let supervisor = Supervisor::new(RuntimeGeneration::new("plugin-host"));
        supervisor.publish_services().await?;
        supervisor.spawn(NativeChildPlugin, (store.clone(), RuntimeGeneration::new("plugin-host"))).await?;
        let children = supervisor.context().try_service::<NativeChildService>()?;
        let cancel = CancellationToken::new();
        let (senses, plugin_senses) = (Senses::default(), Arc::new(RunningPlugins::default()));
        senses.connect(plugin_senses.clone());
        let node = Arc::new(Mutex::new(Node::open(&root.path().join("node"))?));
        let watcher = watch_plugins(&supervisor, store.clone(), node, root.path(), cancel.clone(), plugin_senses.clone(), || {}).await?;
        Ok(Self { root, store, senses, plugins: plugin_senses, children, parent, authority, cancel, watcher, _supervisor: supervisor })
    }

    /// A second connection, as the command line uses.
    fn node(&self) -> Result<Node> {
        Node::open(&self.root.path().join("node"))
    }

    async fn install(&self, version: &str, tool_version: u32) -> Result<()> {
        package::install(&mut self.node()?, self.root.path(), &write_package(self.root.path(), version, tool_version)?, true)?;
        until("the plugin is active", || self.children.has_handler("fixture.read", tool_version)).await
    }

    fn request(&self, kind: &str, version: u32, action: &str) -> ChildToolCall {
        let task_id = EntityId::new();
        ChildToolCall { call_id: task_id.to_string(), task_id, kind: kind.into(), definition_version: version, input: json!({"do": action}) }
    }

    async fn send(&self, call: &ChildToolCall) -> Result<ChildToolOutcome> {
        tokio::time::timeout(Duration::from_secs(20), self.children.call_tool(call, &self.store.external_task(self.parent)?, &self.authority))
            .await.context("a call was never answered")?
    }

    async fn call(&self, kind: &str, version: u32, action: &str) -> Result<ChildToolOutcome> {
        self.send(&self.request(kind, version, action)).await
    }

    fn starts(&self) -> usize {
        std::fs::read_to_string(package::plugin_data_dir(self.root.path(), "fixture").join("starts")).unwrap_or_default().lines().count()
    }

    async fn stop(self) -> Result<()> {
        self.cancel.cancel();
        Ok(tokio::time::timeout(Duration::from_secs(20), self.watcher).await.context("the plugin host did not stop")??)
    }
}

async fn until(what: &str, ready: impl Fn() -> bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        ensure!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

fn text(outcome: &ChildToolOutcome) -> String {
    outcome.result.as_ref().map(Value::to_string).unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_lost_answer_ends_only_its_own_call() -> Result<()> {
    let host = Fixture::start().await?;
    host.install("1.0", 1).await?;
    let mut wrong = host.request("fixture.read", 1, "");
    wrong.input = json!({"do": 5});
    let wrong = host.send(&wrong).await?;
    ensure!(wrong.outcome == "failed" && text(&wrong).contains("does not fit the tool"), "{wrong:?}");
    ensure!(host.starts() == 0, "a plugin without calls must not run");
    // Both start together; the second one outlives the first one's timeout.
    let (lost, other) = tokio::join!(host.call("fixture.write", 1, "silent"), async {
        tokio::time::sleep(Duration::from_millis(700)).await;
        host.call("fixture.read", 1, "sleep 1.6").await
    });
    let (lost, other) = (lost?, other?);
    ensure!(lost.outcome == "unknown" && text(&lost).contains("did not answer within 2 seconds"), "{lost:?}");
    ensure!(other.outcome == "succeeded" && text(&other).contains("1.0 "), "{other:?}");
    // A plugin that answers but does not know what it did: no result either.
    let unsure = host.call("fixture.write", 1, "unsure").await?;
    let settled = host.store.external_operation(unsure.operation_id)?;
    ensure!(unsure.outcome == "unknown" && text(&unsure).matches("op-1").count() == 1, "{unsure:?}");
    ensure!(settled.effect_status == EffectStatus::Unknown && settled.outcome.is_none(), "{settled:?}");
    // An answer beyond the frame limit ends its call at once and says why.
    let started = Instant::now();
    let huge = host.call("fixture.read", 1, "huge").await?;
    ensure!(huge.outcome == "failed" && text(&huge).contains("more than 4 MiB") && started.elapsed() < Duration::from_secs(4), "{huge:?}");
    ensure!(text(&host.call("fixture.read", 1, "structured").await?).contains("rows"), "structured content was lost");
    // A stored object reaches the plugin as a file, only for that call.
    let film = host.store.cas.seal_object(b"the original", "video/mp4", "fixture", "bytes", 1)?.object;
    let mut look = host.request("fixture.read", 1, "film");
    look.input["source"] = json!(film.digest);
    let seen = host.send(&look).await?;
    let observed = &seen.result.as_ref().context("no result")?["observation"];
    ensure!(observed["text"] == "the original\n[picture 1]\n[picture 2]" && observed["moments"] == json!([0.5, 1.5]), "{seen:?}");
    ensure!(host.store.cas.read_object(&serde_json::from_value(observed["images"][1]["digest"].clone())?)? == [0, 1, 2]);
    // `/objects/<64hex>` and `/home/...` also resolve through the bounded input directory.
    let hex = film.digest.canonical_blake3_hex().context("canonical hex")?;
    let mut by_obj = host.request("fixture.read", 1, "film");
    by_obj.input["source"] = json!(format!("/objects/{hex}"));
    ensure!(host.send(&by_obj).await?.outcome == "succeeded");
    let home_dir = host.root.path().join("home");
    std::fs::create_dir_all(&home_dir)?;
    std::fs::write(home_dir.join("local.txt"), b"from-home")?;
    let mut by_home = host.request("fixture.read", 1, "film");
    by_home.input["source"] = json!("/home/local.txt");
    let home_seen = host.send(&by_home).await?;
    ensure!(home_seen.result.as_ref().context("no result")?["observation"]["text"] == "from-home\n[picture 1]\n[picture 2]", "{home_seen:?}");
    let mut escaped = host.request("fixture.read", 1, "film");
    escaped.input["source"] = json!("/home/../shenko.db");
    ensure!(host.send(&escaped).await?.outcome == "failed");
    let mut outside = host.request("fixture.read", 1, "film");
    outside.input["source"] = json!("/etc/hostname");
    ensure!(host.send(&outside).await?.outcome == "failed");
    // As a sense it perceives the same object before anyone asks for it.
    let perceived = host.senses.perceive(&film, "video/mp4").await;
    ensure!(perceived.len() == 1 && perceived[0].by == "fixture.look" && perceived[0].moments == [0.5, 1.5]
        && perceived[0].images.len() == 2 && perceived[0].text.is_empty(), "{perceived:?}");
    ensure!(host.senses.perceive(&film, "image/png").await.is_empty(), "a still picture is not its business");
    ensure!(std::fs::read_dir(package::plugin_data_dir(host.root.path(), "fixture").join("input"))?.next().is_none(), "the file stays behind");
    // Its page is for the owner and leaves no task behind.
    let listed = host.plugins.list();
    ensure!(listed.len() == 1 && listed[0].plugin == "fixture" && listed[0].title == "Fixture" && !host.children.has_handler("page", 1), "{listed:?}");
    ensure!(host.plugins.open("fixture", "zh-CN").await == Ok(json!({"nodes": ["zh-CN"]})));
    ensure!(host.plugins.open("other", "zh-CN").await.is_err());
    let missing = host.call("fixture.read", 1, "silent").await?;
    ensure!(missing.outcome == "failed", "a lost answer without effects is a failure: {missing:?}");
    let settled = host.store.external_operation(missing.operation_id)?;
    ensure!(settled.effect_status == EffectStatus::None, "{settled:?}");
    ensure!(host.starts() == 1, "a timeout must not restart the process");

    // Cancelling the task answers the call too.
    let request = host.request("fixture.read", 1, "sleep 1.9");
    let (cancelled, aborted) = tokio::join!(host.send(&request), async {
        tokio::time::sleep(Duration::from_millis(400)).await;
        host.children.cancel_task(request.task_id, "test")
    });
    aborted?;
    ensure!(cancelled?.outcome != "succeeded");
    ensure!(host.call("fixture.read", 1, "hello").await?.outcome == "succeeded" && host.starts() == 1);
    host.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_crashed_or_mute_process_is_replaced_and_leaves_nothing_behind() -> Result<()> {
    let host = Fixture::start().await?;
    host.install("1.0", 1).await?;
    let crashed = host.call("fixture.write", 1, "crash").await?;
    ensure!(crashed.outcome == "unknown" && text(&crashed).contains("ended before it answered"), "{crashed:?}");
    ensure!(host.call("fixture.read", 1, "hello").await?.outcome == "succeeded" && host.starts() == 2, "no restart after a crash");
    let status = package::read_status(host.root.path(), "fixture").context("no status")?;
    ensure!(status.state == "running" && status.last_error.is_some_and(|error| error.contains('3')), "the crash is not reported");
    let mute = tokio::join!(host.call("fixture.read", 1, "silent"), host.call("fixture.read", 1, "silent"), host.call("fixture.read", 1, "silent"));
    ensure!([mute.0?, mute.1?, mute.2?].iter().all(|call| call.outcome == "failed"));
    ensure!(host.call("fixture.read", 1, "hello").await?.outcome == "succeeded" && host.starts() == 3, "a mute process was kept");

    let spawned = host.call("fixture.read", 1, "spawn").await?;
    let pid = spawned.result.context("no result")?["observation"]["text"].as_str().context("no pid")?.to_owned();
    let alive = |pid: &str| std::fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z "));
    ensure!(alive(&pid));
    let log = std::fs::read_to_string(package::stderr_log(host.root.path(), "fixture"))?;
    ensure!(log.contains("fixture started"), "{log}");
    host.stop().await?;
    until("the plugin's own child process is gone", || !alive(&pid)).await?;

    // A killed host: the plugin ended with its stdin, its child did not.
    let root = tempfile::tempdir()?;
    use std::os::unix::process::CommandExt as _;
    let mut leader = std::process::Command::new("/bin/sh").args(["-c", "sleep 600 >/dev/null & echo $!"]).process_group(0)
        .env("SHENKO_PLUGIN_DATA", package::plugin_data_dir(root.path(), "fixture")).stdout(std::process::Stdio::piped()).spawn()?;
    let mut pid = String::new();
    std::io::Read::read_to_string(leader.stdout.as_mut().context("no stdout")?, &mut pid)?;
    leader.wait()?;
    package::write_status(root.path(), "fixture", &package::ProcessStatus { pid: Some(leader.id()), ..Default::default() })?;
    ensure!(alive(pid.trim()));
    let host = Fixture::start_in(root).await?;
    until("the left child process is gone", || !alive(pid.trim())).await?;
    host.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_never_changes_a_granted_tool() -> Result<()> {
    let host = Fixture::start().await?;
    host.install("1.0", 1).await?;
    let request = host.request("fixture.read", 1, "sleep 1.5");
    let (old, updated) = tokio::join!(host.send(&request), async {
        until("the call runs", || host.starts() == 1).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        host.install("2.0", 2).await
    });
    updated?;
    let old = old?;
    ensure!(old.outcome == "succeeded" && text(&old).contains("1.0 "), "a running call must finish on its own version: {old:?}");
    let refused = host.call("fixture.read", 1, "hello").await?;
    ensure!(refused.outcome == "failed" && text(&refused).contains("replaced"), "{refused:?}");
    ensure!(text(&host.call("fixture.read", 2, "hello").await?).contains("2.0 "));

    package::rollback(&mut host.node()?, host.root.path(), "fixture")?;
    until("the old version is back", || host.children.has_handler("fixture.read", 1)).await?;
    ensure!(text(&host.call("fixture.read", 1, "hello").await?).contains("1.0 "));
    package::set_enabled(&mut host.node()?, host.root.path(), "fixture", false)?;
    until("the tools are gone", || !host.children.has_handler("fixture.read", 1)).await?;
    ensure!(host.call("fixture.read", 1, "hello").await?.outcome == "unavailable");
    ensure!(host.send(&request).await?.outcome == "succeeded", "a finished result must stay readable");
    package::set_enabled(&mut host.node()?, host.root.path(), "fixture", true)?;
    until("the tools are back", || host.children.has_handler("fixture.read", 1)).await?;
    ensure!(host.call("fixture.read", 1, "hello").await?.outcome == "succeeded");
    // A fix behind an unchanged tool keeps the tool version.
    host.install("1.1", 1).await?;
    until("the fixed version runs", || package::read_status(host.root.path(), "fixture").is_some_and(|status| status.version == "1.1")).await?;
    ensure!(text(&host.call("fixture.read", 1, "hello").await?).contains("1.1 "));
    package::remove(&mut host.node()?, host.root.path(), "fixture")?;
    until("the tools are removed", || !host.children.has_handler("fixture.read", 1)).await?;
    ensure!(host.starts() > 0, "removal must keep the plugin's data");
    host.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_changed_file_stops_the_start_and_the_child_learns_why() -> Result<()> {
    let host = Fixture::start().await?;
    host.install("1.0", 1).await?;
    let file = package::installed_package(&host.node()?, "fixture")?.directory(host.root.path())?.join("server.py");
    std::fs::remove_file(&file)?;
    std::fs::write(&file, "print('changed')")?;
    let refused = host.call("fixture.write", 1, "hello").await?;
    ensure!(refused.outcome == "failed", "an unsent call is a failure, not an unknown effect: {refused:?}");
    ensure!(text(&refused).contains("server.py was changed") && host.starts() == 0, "{refused:?}");
    // The reason outlives the plugin's stop.
    package::set_enabled(&mut host.node()?, host.root.path(), "fixture", false)?;
    let status = || package::read_status(host.root.path(), "fixture").unwrap_or_default();
    until("the plugin stopped", || status().state == "stopped").await?;
    ensure!(status().last_error.is_some_and(|error| error.contains("server.py was changed")));
    host.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cognition_only_plugin_activates_with_no_process() -> Result<()> {
    let host = Fixture::start().await?;
    let source = host.root.path().join("source-cognition");
    std::fs::create_dir_all(source.join("cognition"))?;
    std::fs::write(
        source.join("cognition/unit.md"),
        "---\nid: awareness.fixture-note\nversion: 0.1.0\nkind: awareness\ntitle: Fixture Note\ncapability_card: A reflective note.\n---\n\nReflective prose.\n",
    )?;
    std::fs::write(
        source.join("plugin.json"),
        serde_json::to_vec(&json!({
            "schema": "shenko.plugin.v1",
            "id": "fixture-cognition",
            "version": "0.1.0",
            "description": "cognition-only fixture",
            "provides": {"cognition": ["cognition/unit.md"]},
        }))?,
    )?;
    package::install(&mut host.node()?, host.root.path(), &source, true)?;
    let status = || package::read_status(host.root.path(), "fixture-cognition").unwrap_or_default();
    until("the cognition-only plugin is active", || status().state == "active").await?;
    ensure!(status().pid.is_none(), "cognition-only plugin must not spawn a process");
    ensure!(status().last_error.is_none());
    package::set_enabled(&mut host.node()?, host.root.path(), "fixture-cognition", false)?;
    until("the cognition-only plugin stopped", || status().state == "stopped").await?;
    host.stop().await
}
