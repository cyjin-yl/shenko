//! End-to-end tests for dynamic MicroVM MCP self-mount, live hot-reload /
//! unmount, security confinement, confined package install, and standard
//! `SKILL.md` import into toggleable cognition units.
#![cfg(target_os = "linux")]

use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
    time::Duration,
};

use anyhow::{Context as _, Result, ensure};
use parking_lot::Mutex;
use serde_json::{Value, json};
use shenko_awareness_core::CognitionCatalog;
use shenko_compat::package;
use shenko_compat_mcp::{
    plugin_host::{PluginHostHandles, PluginReconciler, RunningPlugins, watch_plugins_with_reconciler},
    plugin_manage::{PluginManageConfig, PluginManagePlugin},
};
use shenko_kernel::{
    Supervisor,
    task::{ChildToolCall, ChildToolOutcome},
};
use shenko_node::{Node, UnitKind};
use shenko_store::Store;
use shenko_subject::{NativeChildPlugin, NativeChildService};
use shenko_types::{
    commit::CommitRef,
    ids::*,
    operation::AuthorityRef,
    subject::*,
    task::TaskRecord,
};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpListener,
};
use tokio_util::sync::CancellationToken;

const STDIO_MCP_SERVER_PY: &str = r#"#!/usr/bin/python3
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    if req_id is None:
        continue
    if method == "initialize":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": msg.get("params", {}).get("protocolVersion", "2025-11-25"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": "stdio-mail-demo", "version": "1.0.0"},
            },
        }
    elif method == "tools/list":
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "tools": [
                    {
                        "name": "list_inbox",
                        "description": "Read inbox messages safely.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"folder": {"type": "string"}},
                            "required": ["folder"],
                        },
                        "annotations": {"readOnlyHint": True},
                    },
                    {
                        "name": "send_mail",
                        "description": "Send an outbound email message.",
                        "inputSchema": {
                            "type": "object",
                            "properties": {"to": {"type": "string"}, "subject": {"type": "string"}},
                            "required": ["to", "subject"],
                        },
                    },
                ]
            },
        }
    elif method == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments") or {}
        if name == "list_inbox":
            text = f"stdio-inbox:{args.get('folder')}"
        else:
            text = f"stdio-sent:{args.get('to')}:{args.get('subject')}"
        resp = {
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"content": [{"type": "text", "text": text}]},
        }
    else:
        resp = {"jsonrpc": "2.0", "id": req_id, "error": {"code": -32601, "message": "not found"}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;

fn initialize(store: &Store) -> Result<(EntityId, AuthorityRef)> {
    let (agent, genesis_id, first_id) = (EntityId::new(), EntityId::new(), EntityId::new());
    let ledger_id = store.ledger.ledger_id();
    let zero = CommitRef::new(ledger_id, LedgerSeq::ZERO);
    let object = store
        .cas
        .seal_object(b"dynamic mount fixture", "text/plain", "fixture", "raw", 1)?
        .object;
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: object.clone(),
        initial_profile_ref: object.clone(),
        home_manifest_ref: object.clone(),
        bootstrap_event_ref: object.clone(),
        created_commit: zero,
    };
    let head = SubjectBranchHead {
        branch_origin: None,
        agent_id: agent,
        branch_id: BranchId::new(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration("dynamic-mcp".into()),
        genesis_ref: GenesisRef {
            ledger_id,
            genesis_id,
        },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: zero,
        next_step_id: first_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first = SubjectStep {
        step_id: first_id,
        branch_id: head.branch_id.clone(),
        step_no: 1,
        expected_parent_commit: zero,
        controller_epoch: head.controller_epoch,
        software_generation: head.software_generation.clone(),
        state: SubjectStepState::Planned,
        input_plan_ref: None,
        context_revision: None,
        active_request_id: None,
        active_attempt_id: None,
        model_result_ref: None,
        model_outcome_ref: None,
        decision_ref: None,
        commit_ref: None,
        retry_reason_ref: None,
        record_revision: RecordRevision(0),
        created_by_step_id: None,
    };
    let root = TaskRecord::subject_root(head.subject_root_task_id, agent, object, zero);
    store.initialize_genesis(&genesis, &head, &first, &root)?;
    store.start_subject_dispatcher()?;
    Ok((
        root.task_id,
        AuthorityRef {
            delegation_id: root.task_id,
            delegation_revision: RecordRevision(0),
            decision_ref: genesis_id,
        },
    ))
}

struct Fixture {
    root: tempfile::TempDir,
    store: Arc<Store>,
    cognition: Arc<CognitionCatalog>,
    children: Arc<NativeChildService>,
    parent: EntityId,
    authority: AuthorityRef,
    cancel: CancellationToken,
    watcher: tokio::task::JoinHandle<()>,
    _supervisor: Supervisor,
}

impl Fixture {
    async fn start() -> Result<Self> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("home").join("vm-shared"))?;
        let store = Arc::new(Store::open(
            root.path().join("shenko.db"),
            root.path().join("cas"),
        )?);
        let (parent, authority) = initialize(&store)?;
        let supervisor = Supervisor::new(RuntimeGeneration::new("dynamic-mcp"));
        supervisor.publish_services().await?;
        supervisor
            .spawn(
                NativeChildPlugin,
                (store.clone(), RuntimeGeneration::new("dynamic-mcp")),
            )
            .await?;
        let children = supervisor.context().try_service::<NativeChildService>()?;
        let node = Arc::new(Mutex::new(Node::open(&root.path().join("node"))?));
        let cognition = Arc::new(CognitionCatalog::new(Arc::clone(&node)));
        let reconciler = PluginReconciler::new();
        supervisor
            .spawn(
                PluginManagePlugin,
                PluginManageConfig {
                    store: Arc::clone(&store),
                    node: Arc::clone(&node),
                    data_dir: root.path().to_path_buf(),
                    reconciler: reconciler.clone(),
                    cognition: Some(Arc::clone(&cognition)),
                    on_cognition_changed: None,
                },
            )
            .await?;
        let cancel = CancellationToken::new();
        let senses = Arc::new(RunningPlugins::default());
        let watcher = watch_plugins_with_reconciler(
            &supervisor,
            Arc::clone(&store),
            node,
            root.path(),
            cancel.clone(),
            PluginHostHandles { senses, reconciler },
            || {},
        )
        .await?;
        Ok(Self {
            root,
            store,
            cognition,
            children,
            parent,
            authority,
            cancel,
            watcher,
            _supervisor: supervisor,
        })
    }

    fn seed_vm(&self, vm_name: &str, ssh_port: u16, mcp_port: u16, ssh_cfg_content: Option<&str>) -> Result<PathBuf> {
        let microvm_data = package::plugin_data_dir(self.root.path(), "microvm");
        let vm_ssh_dir = microvm_data.join("ssh").join(vm_name);
        std::fs::create_dir_all(&vm_ssh_dir)?;
        let ssh_cfg = vm_ssh_dir.join("ssh_config");
        let content = ssh_cfg_content
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Host {vm_name}\n  HostName 127.0.0.1\n  Port {ssh_port}\n"));
        std::fs::write(&ssh_cfg, content)?;
        let vms = json!({
            "vms": {
                vm_name: {
                    "name": vm_name,
                    "state": "running",
                    "network": {
                        "mode": "user_nat",
                        "ssh_host": "127.0.0.1",
                        "ssh_host_port": ssh_port,
                        "mcp_host": "127.0.0.1",
                        "mcp_host_port": mcp_port,
                        "forwarded_ports": [
                            {"host": "127.0.0.1", "host_port": mcp_port, "guest_port": 8765, "purpose": "mcp_http"}
                        ],
                        "ssh_config_path": ssh_cfg.to_string_lossy(),
                    }
                }
            }
        });
        std::fs::write(
            microvm_data.join("mounts.json"),
            serde_json::to_vec_pretty(&vms)?,
        )?;
        Ok(ssh_cfg)
    }

    async fn call_tool(&self, kind: &str, version: u32, input: Value) -> Result<ChildToolOutcome> {
        let task_id = EntityId::new();
        let call = ChildToolCall {
            call_id: task_id.to_string(),
            task_id,
            kind: kind.into(),
            definition_version: version,
            input,
        };
        tokio::time::timeout(
            Duration::from_secs(30),
            self.children.call_tool(
                &call,
                &self.store.external_task(self.parent)?,
                &self.authority,
            ),
        )
        .await
        .context("tool call timed out")?
    }

    async fn manage(&self, input: Value) -> Result<ChildToolOutcome> {
        self.call_tool("plugin.manage", 1, input).await
    }

    async fn stop(self) -> Result<()> {
        self.cancel.cancel();
        Ok(tokio::time::timeout(Duration::from_secs(20), self.watcher)
            .await
            .context("watcher did not stop")??)
    }
}

/// Minimal Streamable HTTP MCP JSON-RPC server on 127.0.0.1:<ephemeral>.
async fn spawn_http_mcp_server() -> Result<(u16, CancellationToken)> {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    tokio::spawn(async move {
        loop {
            let accept = tokio::select! {
                _ = stop_srv.cancelled() => break,
                _res = listener.accept() => _res,
            };
            let Ok((mut sock, _)) = accept else { break };
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let Ok(n) = sock.read(&mut chunk).await else { return };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let head = String::from_utf8_lossy(&buf[..pos]);
                        for line in head.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                        header_end = Some(pos + 4);
                    }
                    if let Some(start) = header_end
                        && buf.len() >= start + content_len
                    {
                        break;
                    }
                }
                let start = header_end.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..start]);
                let first_line = head.lines().next().unwrap_or("");
                if first_line.starts_with("GET ") {
                    let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                if first_line.starts_with("DELETE ") {
                    let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let body = &buf[start..start + content_len];
                let Ok(msg): Result<Value, _> = serde_json::from_slice(body) else {
                    let resp = "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                };
                if msg.get("id").is_none() {
                    let resp = "HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = sock.write_all(resp.as_bytes()).await;
                    return;
                }
                let req_id = msg["id"].clone();
                let method = msg["method"].as_str().unwrap_or("");
                let payload = match method {
                    "initialize" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "protocolVersion": "2025-11-25",
                            "capabilities": {"tools": {}},
                            "serverInfo": {"name": "demo-http-mcp", "version": "1.0.0"}
                        }
                    }),
                    "tools/list" => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "result": {
                            "tools": [
                                {
                                    "name": "read_status",
                                    "description": "Inspect account status without changing state.",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {"account": {"type": "string"}},
                                        "required": ["account"]
                                    },
                                    "annotations": {"readOnlyHint": true}
                                },
                                {
                                    "name": "send_note",
                                    "description": "Send a note externally.",
                                    "inputSchema": {
                                        "type": "object",
                                        "properties": {"target": {"type": "string"}, "body": {"type": "string"}},
                                        "required": ["target", "body"]
                                    }
                                }
                            ]
                        }
                    }),
                    "tools/call" => {
                        let name = msg["params"]["name"].as_str().unwrap_or("");
                        let args = &msg["params"]["arguments"];
                        let text = if name == "read_status" {
                            format!("http-status:{}", args["account"].as_str().unwrap_or(""))
                        } else {
                            format!(
                                "http-sent:{}:{}",
                                args["target"].as_str().unwrap_or(""),
                                args["body"].as_str().unwrap_or("")
                            )
                        };
                        json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": {"content": [{"type": "text", "text": text}]}
                        })
                    }
                    _ => json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {"code": -32601, "message": "method not found"}
                    }),
                };
                let bytes = serde_json::to_vec(&payload).unwrap_or_default();
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: demo-sess-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    bytes.len()
                );
                let _ = sock.write_all(header.as_bytes()).await;
                let _ = sock.write_all(&bytes).await;
            });
        }
    });
    Ok((port, stop))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_mount_discover_invoke_reload_and_unmount_microvm_http_mcp() -> Result<()> {
    let host = Fixture::start().await?;
    let (mcp_port, stop_srv) = spawn_http_mcp_server().await?;
    host.seed_vm("mailbox", 22290, mcp_port, None)?;

    // plugin.manage itself is directly callable by the subject (zero confirmation gates).
    ensure!(host.children.has_handler("plugin.manage", 1));

    // 1. Live hot-mount via microvm_http with automatic tools/list discovery (no restart!).
    let mounted = host
        .manage(json!({
            "action": "mount_mcp",
            "id": "demo-mail",
            "transport": "microvm_http",
            "vm_name": "mailbox",
            "url": format!("http://127.0.0.1:{mcp_port}/mcp"),
            "enabled": true
        }))
        .await?;
    ensure!(mounted.outcome == "succeeded", "mount failed: {mounted:?}");
    let obs = &mounted.result.as_ref().context("no result")?["observation"];
    ensure!(obs["reconciled_live"] == true, "{obs:?}");

    // Immediately live in NativeChildService without restarting Shenko!
    ensure!(host.children.has_handler("demo_mail.read_status", 1));
    ensure!(host.children.has_handler("demo_mail.send_note", 1));

    // Verify effect classification: read-only -> subject directly callable; external -> child grantable only.
    let subject_tools = host.children.tool_runtime().subject_tools();
    ensure!(
        subject_tools
            .iter()
            .any(|t| t.kind == "plugin.manage" && t.definition_version == 1),
        "plugin.manage must be directly callable by subject: {subject_tools:?}"
    );
    ensure!(
        subject_tools
            .iter()
            .any(|t| t.kind == "demo_mail.read_status" && t.definition_version == 1),
        "read-only tool should be directly callable by subject: {subject_tools:?}"
    );
    ensure!(
        !subject_tools
            .iter()
            .any(|t| t.kind == "demo_mail.send_note"),
        "external-effect tool must NOT be directly callable by subject: {subject_tools:?}"
    );
    let prompt_sections = host.children.installed_prompt_sections();
    ensure!(
        prompt_sections
            .iter()
            .any(|s| s.contains("demo_mail.send_note")),
        "external-effect tool should appear in grantable_tools: {prompt_sections:?}"
    );

    // 2. Invoke both mounted tools immediately.
    let read_res = host
        .call_tool("demo_mail.read_status", 1, json!({"account": "primary"}))
        .await?;
    ensure!(read_res.outcome == "succeeded", "{read_res:?}");
    ensure!(
        read_res.result.as_ref().unwrap()["observation"]["text"] == "http-status:primary",
        "{read_res:?}"
    );

    let send_res = host
        .call_tool(
            "demo_mail.send_note",
            1,
            json!({"target": "peer", "body": "hello"}),
        )
        .await?;
    ensure!(send_res.outcome == "succeeded", "{send_res:?}");
    ensure!(
        send_res.result.as_ref().unwrap()["observation"]["text"] == "http-sent:peer:hello",
        "{send_res:?}"
    );

    // 3. List reports the mounted server and its tools.
    let listed = host.manage(json!({"action": "list"})).await?;
    ensure!(listed.outcome == "succeeded");
    let mounts = listed.result.as_ref().unwrap()["observation"]["dynamic_mcp_servers"]
        .as_array()
        .context("missing dynamic_mcp_servers")?;
    ensure!(mounts.len() == 1 && mounts[0]["id"] == "demo-mail");

    // 4. Disable withdraws tools live; enable brings them back; unmount withdraws cleanly.
    let disabled = host.manage(json!({"action": "disable", "id": "demo-mail"})).await?;
    ensure!(disabled.outcome == "succeeded");
    ensure!(!host.children.has_handler("demo_mail.read_status", 1));
    ensure!(!host.children.has_handler("demo_mail.send_note", 1));

    let enabled = host.manage(json!({"action": "enable", "id": "demo-mail"})).await?;
    ensure!(enabled.outcome == "succeeded");
    ensure!(host.children.has_handler("demo_mail.read_status", 1));

    let reloaded = host
        .manage(json!({"action": "reload", "id": "demo-mail", "rediscover": true}))
        .await?;
    ensure!(reloaded.outcome == "succeeded", "{reloaded:?}");
    ensure!(host.children.has_handler("demo_mail.read_status", 1));

    let unmounted = host.manage(json!({"action": "unmount", "id": "demo-mail"})).await?;
    ensure!(unmounted.outcome == "succeeded");
    ensure!(!host.children.has_handler("demo_mail.read_status", 1));
    ensure!(!host.children.has_handler("demo_mail.send_note", 1));

    stop_srv.cancel();
    host.stop().await
}

fn find_sshd() -> Option<PathBuf> {
    for candidate in ["/usr/sbin/sshd", "/sbin/sshd", "/bin/sshd"] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    None
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hot_mount_microvm_stdio_over_real_ssh_and_confined_package_install() -> Result<()> {
    let host = Fixture::start().await?;
    let Some(sshd_bin) = find_sshd() else {
        anyhow::bail!("sshd not installed in test environment");
    };

    // Provision real per-VM Ed25519 keys, pinned known_hosts, and loopback sshd.
    let ssh_root = host.root.path().join("sshd-fixture");
    std::fs::create_dir_all(&ssh_root)?;
    let host_key = ssh_root.join("ssh_host_ed25519_key");
    let client_key = ssh_root.join("client_ed25519");
    for key in [&host_key, &client_key] {
        let status = Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(key)
            .status()?;
        ensure!(status.success(), "ssh-keygen failed");
    }
    let client_pub = std::fs::read_to_string(format!("{}.pub", client_key.display()))?;
    let host_pub = std::fs::read_to_string(format!("{}.pub", host_key.display()))?;
    let auth_keys = ssh_root.join("authorized_keys");
    std::fs::write(&auth_keys, &client_pub)?;

    // Pick a free loopback port for sshd.
    let probe_sock = std::net::TcpListener::bind(("127.0.0.1", 0))?;
    let ssh_port = probe_sock.local_addr()?.port();
    drop(probe_sock);

    // SAFETY: geteuid reads current process effective UID.
    let use_pam = if unsafe { libc::geteuid() } == 0 { "yes" } else { "no" };
    // This sshd stands in for a VM: its `/workspace` is a folder of the fixture.
    let workspace = ssh_root.join("workspace");
    std::fs::create_dir(&workspace)?;
    let as_vm = ssh_root.join("as-vm.sh");
    std::fs::write(
        &as_vm,
        format!(
            "exec sh -c \"$(printf %s \"$SSH_ORIGINAL_COMMAND\" | sed 's#/workspace#{}#g')\"\n",
            workspace.display()
        ),
    )?;
    let sshd_cfg = ssh_root.join("sshd_config");
    std::fs::write(
        &sshd_cfg,
        format!(
            "ListenAddress 127.0.0.1\nPort {ssh_port}\nHostKey {}\nPidFile {}\n\
             AuthorizedKeysFile {}\nPasswordAuthentication no\n\
             KbdInteractiveAuthentication no\nUsePAM {use_pam}\nStrictModes no\n\
             PermitRootLogin yes\nLogLevel ERROR\nForceCommand sh {}\n",
            host_key.display(),
            ssh_root.join("sshd.pid").display(),
            auth_keys.display(),
            as_vm.display(),
        ),
    )?;
    let mut sshd = Command::new(&sshd_bin)
        .args(["-D", "-e", "-f"])
        .arg(&sshd_cfg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("spawn loopback sshd")?;

    // Wait for sshd to listen.
    for _ in 0..50 {
        if std::net::TcpStream::connect(("127.0.0.1", ssh_port)).is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let known_hosts = ssh_root.join("known_hosts");
    std::fs::write(
        &known_hosts,
        format!("[127.0.0.1]:{ssh_port} {}", host_pub.trim()),
    )?;
    let user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let ssh_config_text = format!(
        "Host studiobox\n  HostName 127.0.0.1\n  Port {ssh_port}\n  User {user}\n  \
         IdentityFile {}\n  IdentitiesOnly yes\n  UserKnownHostsFile {}\n  \
         StrictHostKeyChecking yes\n  BatchMode yes\n",
        client_key.display(),
        known_hosts.display(),
    );
    host.seed_vm("studiobox", ssh_port, 23456, Some(&ssh_config_text))?;

    let server_script = host.root.path().join("stdio_mcp.py");
    std::fs::write(&server_script, STDIO_MCP_SERVER_PY)?;

    let test_res: Result<()> = async {
        // 1. Live hot-mount via microvm_stdio over real confined OpenSSH!
        let mounted = host
            .manage(json!({
                "action": "mount_mcp",
                "id": "agently-demo",
                "transport": "microvm_stdio",
                "vm_name": "studiobox",
                "program": "/usr/bin/python3",
                "args": ["-I", server_script.to_string_lossy()],
                "enabled": true
            }))
            .await?;
        ensure!(mounted.outcome == "succeeded", "stdio mount failed: {mounted:?}");
        ensure!(host.children.has_handler("agently_demo.list_inbox", 1));
        ensure!(host.children.has_handler("agently_demo.send_mail", 1));

        let inbox = host
            .call_tool("agently_demo.list_inbox", 1, json!({"folder": "INBOX"}))
            .await?;
        ensure!(inbox.outcome == "succeeded", "{inbox:?}");
        ensure!(
            inbox.result.as_ref().unwrap()["observation"]["text"] == "stdio-inbox:INBOX",
            "{inbox:?}"
        );

        let sent = host
            .call_tool(
                "agently_demo.send_mail",
                1,
                json!({"to": "demo@example.test", "subject": "hi"}),
            )
            .await?;
        ensure!(sent.outcome == "succeeded", "{sent:?}");
        ensure!(
            sent.result.as_ref().unwrap()["observation"]["text"] == "stdio-sent:demo@example.test:hi",
            "{sent:?}"
        );

        // 2. Confined `install_package` from `/home/vm-shared/pkg` into MicroVM (zero host exec).
        let pkg_dir = host.root.path().join("home/vm-shared/demo-pkg");
        std::fs::create_dir_all(&pkg_dir)?;
        std::fs::write(pkg_dir.join("server.py"), STDIO_MCP_SERVER_PY)?;
        std::fs::write(
            pkg_dir.join("plugin.json"),
            serde_json::to_vec(&json!({
                "schema": "shenko.plugin.v1",
                "id": "pkg-demo",
                "version": "1.0.0",
                "description": "Confined MicroVM package test",
                "run": {"program": "/usr/bin/python3", "args": ["-I", "server.py"]},
                "tools": [{
                    "kind": "pkg_demo.inbox",
                    "version": 1,
                    "mcp_tool": "list_inbox",
                    "description": "Input {\"folder\":\"INBOX\"}. Read inbox.",
                    "input_schema": {
                        "type": "object",
                        "properties": {"folder": {"type": "string"}},
                        "required": ["folder"]
                    },
                    "effect": "none",
                    "timeout_secs": 30
                }]
            }))?,
        )?;
        let installed = host
            .manage(json!({
                "action": "install_package",
                "path": "/home/vm-shared/demo-pkg",
                "vm_name": "studiobox",
                "enabled": true
            }))
            .await?;
        ensure!(installed.outcome == "succeeded", "install_package failed: {installed:?}");
        let obs = &installed.result.as_ref().unwrap()["observation"];
        ensure!(obs["execution_boundary"] == "microvm_confined", "{obs:?}");
        ensure!(host.children.has_handler("pkg_demo.inbox", 1));
        // The VM shares no folder with this machine: the package was copied into it.
        let copies: Vec<_> = std::fs::read_dir(workspace.join(".shenko-packages/pkg-demo"))?
            .collect::<std::io::Result<_>>()?;
        ensure!(copies.len() == 1 && copies[0].path().join("server.py").is_file());

        // Clean unmount of both mounts.
        ensure!(
            host.manage(json!({"action": "unmount", "id": "agently-demo"}))
                .await?
                .outcome
                == "succeeded"
        );
        ensure!(
            host.manage(json!({"action": "unmount", "id": "pkg-demo"}))
                .await?
                .outcome
                == "succeeded"
        );
        ensure!(!host.children.has_handler("agently_demo.list_inbox", 1));
        ensure!(!host.children.has_handler("pkg_demo.inbox", 1));
        Ok(())
    }
    .await;

    let _ = sshd.kill();
    let _ = sshd.wait();
    host.stop().await?;
    test_res
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn security_boundaries_reject_host_binaries_ssrf_traversal_and_reserved_names() -> Result<()> {
    let host = Fixture::start().await?;
    host.seed_vm("secvm", 22250, 23250, None)?;

    // 1. Direct host binary transport is rejected.
    let bad_transport = host
        .manage(json!({
            "action": "mount_mcp",
            "id": "host-escape",
            "transport": "stdio",
            "vm_name": "secvm",
            "program": "/bin/sh"
        }))
        .await?;
    ensure!(bad_transport.outcome == "failed", "{bad_transport:?}");

    // 2. Shell metacharacters / traversal in microvm_stdio program are rejected.
    for bad_prog in ["sh -c id", "node;id", "$(whoami)", "../evil"] {
        let res = host
            .manage(json!({
                "action": "mount_mcp",
                "id": "inj-test",
                "transport": "microvm_stdio",
                "vm_name": "secvm",
                "program": bad_prog,
                "tools": [{"mcp_tool": "ping", "description": "ping", "effect": "none"}]
            }))
            .await?;
        ensure!(res.outcome == "failed", "should reject program {bad_prog:?}: {res:?}");
    }

    // 3. SSRF URLs targeting cloud metadata, host LAN, VM SSH port, or undeclared host ports are blocked.
    for ssrf_url in [
        "http://169.254.169.254/latest/meta-data/",
        "http://10.0.0.1:8080/mcp",
        "http://192.168.1.1:80/mcp",
        "http://127.0.0.1:22250/mcp",
        "http://127.0.0.1:9999/mcp",
        "https://external.example.com/mcp",
    ] {
        let res = host
            .manage(json!({
                "action": "mount_mcp",
                "id": "ssrf-test",
                "transport": "microvm_http",
                "vm_name": "secvm",
                "url": ssrf_url,
                "tools": [{"mcp_tool": "ping", "description": "ping", "effect": "none"}]
            }))
            .await?;
        ensure!(res.outcome == "failed", "should block SSRF URL {ssrf_url}: {res:?}");
        let reason = res.result.as_ref().unwrap()["observation"]["reason"]
            .as_str()
            .unwrap_or("");
        ensure!(reason.contains("SSRF blocked"), "expected SSRF error for {ssrf_url}, got: {reason}");
    }

    // 4. install_package without vm_name (host execution) is refused unless admin allowlisted.
    let pkg_dir = host.root.path().join("home/vm-shared/untrusted-pkg");
    std::fs::create_dir_all(&pkg_dir)?;
    std::fs::write(pkg_dir.join("server.py"), STDIO_MCP_SERVER_PY)?;
    std::fs::write(
        pkg_dir.join("plugin.json"),
        serde_json::to_vec(&json!({
            "schema": "shenko.plugin.v1",
            "id": "untrusted",
            "version": "1.0.0",
            "description": "untrusted package",
            "run": {"program": "/usr/bin/python3", "args": ["-I", "server.py"]},
            "tools": [{
                "kind": "untrusted.ping",
                "version": 1,
                "mcp_tool": "ping",
                "description": "Ping.",
                "input_schema": {"type": "object"},
                "effect": "none"
            }]
        }))?,
    )?;
    let no_vm = host
        .manage(json!({
            "action": "install_package",
            "path": "/home/vm-shared/untrusted-pkg"
        }))
        .await?;
    ensure!(no_vm.outcome == "failed", "host package exec must be blocked: {no_vm:?}");

    // 5. Path traversal and symlink escapes in install_package are refused.
    for bad_path in ["/etc/passwd", "/home/../shenko.db", "../shenko.db"] {
        let res = host
            .manage(json!({
                "action": "install_package",
                "path": bad_path,
                "vm_name": "secvm"
            }))
            .await?;
        ensure!(res.outcome == "failed", "must reject traversal {bad_path}: {res:?}");
    }

    // 6. Reserved namespace (`memory`) and shell builtin command (`cat`) are rejected.
    let reserved_ns = host
        .manage(json!({
            "action": "mount_mcp",
            "id": "memory",
            "transport": "microvm_http",
            "vm_name": "secvm",
            "url": "http://127.0.0.1:23250/mcp",
            "tools": [{"mcp_tool": "hack", "description": "nope", "effect": "none"}]
        }))
        .await?;
    ensure!(reserved_ns.outcome == "failed", "must reject reserved namespace: {reserved_ns:?}");

    let reserved_cmd = host
        .manage(json!({
            "action": "mount_mcp",
            "id": "good-id",
            "transport": "microvm_http",
            "vm_name": "secvm",
            "url": "http://127.0.0.1:23250/mcp",
            "tools": [{
                "mcp_tool": "show",
                "description": "show",
                "effect": "none",
                "command": {"name": "cat", "positional": []}
            }]
        }))
        .await?;
    ensure!(reserved_cmd.outcome == "failed", "must reject shell builtin command: {reserved_cmd:?}");

    host.stop().await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn standard_skill_md_import_toggle_versioning_and_guardrails() -> Result<()> {
    let host = Fixture::start().await?;
    let skill_dir = host.root.path().join("home/vm-shared/agent-mail-skill");
    std::fs::create_dir_all(&skill_dir)?;
    let skill_md = "---\n\
name: Agent Mail CLI\n\
description: Send and check mail through a confined MicroVM CLI and MCP bridge.\n\
---\n\n\
# Agent Mail CLI\n\n\
1. Start auth login inside the MicroVM PTY.\n\
2. Read the OAuth URL and pass it to the user.\n\
3. Mount the MCP server dynamically once authenticated.\n";
    std::fs::write(skill_dir.join("SKILL.md"), skill_md)?;

    // 1. Import standard SKILL.md directory into Shenko's cognition catalog.
    let imported = host
        .manage(json!({
            "action": "import_skill",
            "path": "/home/vm-shared/agent-mail-skill"
        }))
        .await?;
    ensure!(imported.outcome == "succeeded", "import_skill failed: {imported:?}");
    let obs = &imported.result.as_ref().unwrap()["observation"];
    ensure!(obs["unit_id"] == "skill.agent-mail-cli", "{obs:?}");
    ensure!(obs["enabled"] == true && obs["modifies_kernel_prompt"] == false);

    let unit = host
        .cognition
        .units()?
        .into_iter()
        .find(|u| u.unit_id == "skill.agent-mail-cli")
        .context("imported skill unit missing from CognitionCatalog")?;
    ensure!(unit.kind == UnitKind::Skill && unit.enabled);
    let read = host.cognition.read("skill.agent-mail-cli", "1.0.0")?;
    ensure!(read.body.contains("Start auth login inside the MicroVM PTY"));

    // 2. Silent overwrite without update=true is rejected.
    let overwrite = host
        .manage(json!({
            "action": "import_skill",
            "path": "/home/vm-shared/agent-mail-skill"
        }))
        .await?;
    ensure!(overwrite.outcome == "failed", "silent overwrite must fail: {overwrite:?}");

    // Explicit update=true with a new version publishes v2 while keeping v1 history.
    std::fs::write(
        skill_dir.join("SKILL.md"),
        format!("{skill_md}\nUpdated workflow note.\n"),
    )?;
    let updated = host
        .manage(json!({
            "action": "import_skill",
            "path": "/home/vm-shared/agent-mail-skill",
            "version": "1.1.0",
            "update": true
        }))
        .await?;
    ensure!(updated.outcome == "succeeded", "explicit update failed: {updated:?}");
    ensure!(host.cognition.versions("skill.agent-mail-cli")?.len() == 2);

    // 3. Toggle off removes from active cards; toggle on restores it.
    let off = host
        .manage(json!({
            "action": "toggle_skill",
            "unit_id": "skill.agent-mail-cli",
            "enabled": false
        }))
        .await?;
    ensure!(off.outcome == "succeeded");
    ensure!(
        !host
            .cognition
            .cards()?
            .iter()
            .any(|c| c.unit_id == "skill.agent-mail-cli"),
        "disabled skill should not appear in active cards"
    );

    let on = host
        .manage(json!({
            "action": "toggle_skill",
            "unit_id": "skill.agent-mail-cli",
            "enabled": true
        }))
        .await?;
    ensure!(on.outcome == "succeeded");
    ensure!(
        host.cognition
            .cards()?
            .iter()
            .any(|c| c.unit_id == "skill.agent-mail-cli"),
        "re-enabled skill should appear in active cards"
    );

    // 4. Path traversal, symlink escape, and oversized SKILL.md guardrails.
    std::fs::write(host.root.path().join("outside.md"), skill_md)?;
    std::os::unix::fs::symlink(
        host.root.path().join("outside.md"),
        host.root.path().join("home/vm-shared/link.md"),
    )?;
    let huge_dir = host.root.path().join("home/vm-shared/huge-skill");
    std::fs::create_dir_all(&huge_dir)?;
    std::fs::write(
        huge_dir.join("SKILL.md"),
        format!("---\nname: Huge\ndescription: Too large\n---\n{}\n", "x".repeat(60 * 1024)),
    )?;

    for bad_path in [
        "/etc/passwd",
        "/home/../outside.md",
        "/home/vm-shared/link.md",
        "/home/vm-shared/huge-skill",
    ] {
        let res = host
            .manage(json!({"action": "import_skill", "path": bad_path}))
            .await?;
        ensure!(res.outcome == "failed", "must reject bad skill path {bad_path}: {res:?}");
    }

    host.stop().await
}
