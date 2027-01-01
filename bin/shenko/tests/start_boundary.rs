//! One actual CLI/control journey. The HTTP observer holds the real inference
//! connection through ordinary stop and authority-failure cleanup: admission,
//! owned shutdown and Unknown recovery, never a model-quality success claim.
#![cfg(unix)]

use std::{
    fs,
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use shenko_types::ids::EntityId;

fn command(root: &Path, log_level: &str) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_shenko"));
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // The endpoints surface keeps its private keys under the node's own
        // config directory; a sanitized process has to name one.
        .env("XDG_CONFIG_HOME", root.join("xdg-config"))
        .arg("--data-dir")
        .arg(root)
        .arg("--log")
        .arg(log_level);
    command
}

#[test]
fn cli_only_napcat_zero_account_is_refused_before_store_open() -> Result<()> {
    let root = std::env::temp_dir().join(format!("shenko-start-napcat-{}", EntityId::new()));
    fs::create_dir(&root)?;
    let data_dir = root.join("occupied-data");
    fs::write(&data_dir, b"original file")?;
    let output = command(&data_dir, "warn")
        .args(["start", "--napcat-cli-url", "http://127.0.0.1:9", "--napcat-account", "0"])
        .output()?;
    ensure!(!output.status.success(), "zero NapCat account was admitted");
    let stderr = String::from_utf8(output.stderr)?;
    ensure!(stderr.contains("NapCat persistent ingress requires a positive --napcat-account"),
        "startup did not refuse the account before opening the data path: {stderr}");
    ensure!(fs::read(data_dir)? == b"original file", "startup changed the existing data path");
    Ok(())
}

struct OwnedRuntime(Child);

impl OwnedRuntime {
    fn signal_group(&mut self, signal: i32) -> Result<()> {
        if self.0.try_wait()?.is_none() {
            let pid = i32::try_from(self.0.id()).context("owned process ID is out of range")?;
            // Include descendants still belonging to this owned process group.
            if unsafe { libc::kill(-pid, signal) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(error.into());
                }
            }
        }
        Ok(())
    }

    fn wait_for(&mut self, timeout: Duration) -> Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            ensure!(
                Instant::now() < deadline,
                "owned process exit deadline exceeded"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    fn pause(&mut self) -> Result<()> {
        self.signal_group(libc::SIGSTOP)?;
        let pid = i32::try_from(self.0.id()).context("owned process ID is out of range")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut status = 0;
            // Observe this owned child's actual stop, not an assumed delay.
            // WUNTRACED does not reap a stopped child; Child still owns exit.
            let observed = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
            if observed == pid {
                ensure!(libc::WIFSTOPPED(status), "owned process exited before the teardown barrier");
                return Ok(());
            }
            if observed < 0 { return Err(std::io::Error::last_os_error().into()); }
            ensure!(Instant::now() < deadline, "owned process did not enter its stop barrier");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn stop(&mut self) -> Result<()> {
        self.signal_group(libc::SIGINT)?;
        let status = self.wait_for(Duration::from_secs(30))?;
        ensure!(
            status.success(),
            "runtime did not stop cleanly: {status}"
        );
        Ok(())
    }

    fn kill_and_join(&mut self) -> Result<()> {
        self.signal_group(libc::SIGKILL)?;
        self.wait_for(Duration::from_secs(5))?;
        Ok(())
    }
}

impl Drop for OwnedRuntime {
    fn drop(&mut self) {
        if let Err(error) = self.kill_and_join() {
            eprintln!("owned runtime cleanup was not confirmed: {error:#}");
        }
    }
}

struct Observer {
    address: SocketAddr,
    requests: mpsc::Receiver<Vec<u8>>,
    hold_next_metadata: Arc<AtomicBool>,
    held_metadata: mpsc::Receiver<()>,
    closed_metadata: mpsc::Receiver<&'static str>,
    closed_inference: mpsc::Receiver<&'static str>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl Observer {
    fn new(logs: &Path) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (sent, requests) = mpsc::channel();
        let (held, held_metadata) = mpsc::channel();
        let (closed, closed_metadata) = mpsc::channel();
        let (inference_closed, closed_inference) = mpsc::channel();
        let hold_next_metadata = Arc::new(AtomicBool::new(false));
        let holding = Arc::clone(&hold_next_metadata);
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let logs = logs.to_path_buf();
        let worker = thread::spawn(move || -> Result<()> {
            let mut number = 0;
            while !stopping.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut wire = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let count = stream.read(&mut buffer)?;
                    if count == 0 {
                        // A client that connects and closes before sending a
                        // complete request is an aborted connection, not a
                        // model request: a metadata probe cancelled while the
                        // runtime is paused, fenced or stopping can close its
                        // freshly connected socket before writing the request.
                        // Ignore it and keep serving real requests.
                        break;
                    }
                    wire.extend_from_slice(&buffer[..count]);
                    let Some(end) = wire.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = std::str::from_utf8(&wire[..end])?;
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then_some(value.trim())
                        })
                        .unwrap_or("0")
                        .parse::<usize>()?;
                    if wire.len() < end + 4 + length {
                        continue;
                    }
                    fs::write(logs.join(format!("model-{number:03}.request")), &wire)?;
                    number += 1;
                    if headers.starts_with("GET /v1/models ")
                        && holding.swap(false, Ordering::AcqRel)
                    {
                        // The owner observes the complete real GET before
                        // SIGINT. Keep this connection open without replying:
                        // success must come from runtime cancellation, not
                        // from a fixture response or a dropped listener.
                        held.send(())?;
                        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
                        let deadline = Instant::now() + Duration::from_secs(40);
                        let ending = loop {
                            ensure!(
                                !stopping.load(Ordering::Acquire),
                                "metadata observer stopped before the client"
                            );
                            ensure!(
                                Instant::now() < deadline,
                                "client did not cancel pending metadata HTTP"
                            );
                            match stream.read(&mut buffer) {
                                Ok(0) => break "client_eof",
                                Ok(_) => {
                                    anyhow::bail!("unexpected bytes after the held metadata GET")
                                }
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        std::io::ErrorKind::WouldBlock
                                            | std::io::ErrorKind::TimedOut
                                    ) => {}
                                Err(error)
                                    if error.kind() == std::io::ErrorKind::ConnectionReset =>
                                {
                                    break "client_reset";
                                }
                                Err(error) => return Err(error.into()),
                            }
                        };
                        fs::write(logs.join("metadata-cancelled.txt"), ending)?;
                        closed.send(ending)?;
                        break;
                    }
                    if headers.starts_with("GET /v1/models ") {
                        let body = r#"{"data":[{"id":"dispatch-observer","max_model_len":65536}]}"#;
                        let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                        if let Err(error) = stream.write_all(response.as_bytes()) {
                            // An ordinary read-only discovery probe has its own shorter deadline.
                            // The held metadata and inference paths still require a peer ending.
                            if !matches!(error.kind(), std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset) {
                                return Err(error).context("writing the ordinary model discovery response");
                            }
                            fs::write(logs.join(format!("model-{:03}.reply-error", number - 1)), error.to_string())?;
                        }
                    } else if headers.starts_with("POST /v1/chat/completions ") {
                        sent.send(wire[end + 4..end + 4 + length].to_vec())?;
                        // No response, server timeout or deliberate peer
                        // disconnect can unblock the runtime. Only its owned
                        // Runtime cancellation can close this local HTTP exchange.
                        stream.set_read_timeout(Some(Duration::from_millis(100)))?;
                        let deadline = Instant::now() + Duration::from_secs(40);
                        let ending = loop {
                            ensure!(!stopping.load(Ordering::Acquire), "inference observer stopped before the client");
                            ensure!(Instant::now() < deadline, "client did not close held inference HTTP");
                            match stream.read(&mut buffer) {
                                Ok(0) => break "client_eof",
                                Ok(_) => anyhow::bail!("unexpected bytes after the held inference POST"),
                                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock
                                    | std::io::ErrorKind::TimedOut) => {},
                                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break "client_reset",
                                Err(error) => return Err(error.into()),
                            }
                        };
                        fs::write(logs.join(format!("model-{:03}.inference-ending", number - 1)), ending)?;
                        let original = logs.join("inference-cancelled.txt");
                        if !original.exists() { fs::write(original, ending)?; }
                        inference_closed.send(ending)?;
                    } else if headers.starts_with("GET /metrics ") {
                        // This journey isolates request recovery, not the
                        // broker's unknown-capacity cautious startup. Publish
                        // real KV geometry so the recovered Unknown charge does
                        // not turn the fixture into a permanent one-slot domain.
                        let body = concat!(
                            "# HELP vllm:cache_config_info Information of the LLMEngine CacheConfig\n",
                            "# TYPE vllm:cache_config_info gauge\n",
                            "vllm:cache_config_info{block_size=\"16\",enable_prefix_caching=\"True\",num_gpu_blocks=\"1024\"} 1.0\n",
                        );
                        let response = format!("HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                        stream.write_all(response.as_bytes())?;
                    } else {
                        stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")?;
                    }
                    break;
                }
            }
            Ok(())
        });
        Ok(Self {
            address,
            requests,
            hold_next_metadata,
            held_metadata,
            closed_metadata,
            closed_inference,
            stop,
            worker: Some(worker),
        })
    }

    fn finish(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("HTTP observer panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("HTTP observer cleanup failed: {error:#}");
        }
    }
}

fn start(
    root: &Path,
    data_dir: &Path,
    port: u16,
    boundary: Option<EntityId>,
    model: SocketAddr,
    label: &str,
) -> Result<OwnedRuntime> {
    let log = fs::File::create(root.join(format!("{label}.log")))?;
    let mut command = command(data_dir, "info");
    command.arg("start").arg("--port").arg(port.to_string());
    // No ambient encounter peer may enter this journey's exact step accounting.
    command.env("SHENKO_ENCOUNTER_LAN", "off");
    if let Some(boundary) = boundary { command.arg("--pause-at-start").arg(boundary.to_string()); }
    Ok(OwnedRuntime(
        command
            .env("SHENKO_USE_LOCAL_MODEL", "1")
            .env("SHENKO_LOCAL_MODEL_URL", format!("http://{model}"))
            .env("SHENKO_LOCAL_MODEL", "dispatch-observer")
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .process_group(0)
            .spawn()?,
    ))
}

fn ready(runtime: &mut OwnedRuntime, port: u16) -> Result<Value> {
    // This includes opening the installation and initializing the Node store.
    wait_for_self(runtime, port, Duration::from_secs(120), None)
}

fn wait_for_self(
    runtime: &mut OwnedRuntime,
    port: u16,
    timeout: Duration,
    expected_status: Option<&str>,
) -> Result<Value> {
    let address: SocketAddr = format!("127.0.0.1:{port}").parse()?;
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        ensure!(
            runtime.0.try_wait()?.is_none(),
            "runtime exited before its real UI was ready"
        );
        if let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(200)) {
            stream.set_read_timeout(Some(Duration::from_secs(1)))?;
            let mut response = String::new();
            let probe = stream
                .write_all(b"GET /api/self HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")
                .and_then(|()| stream.read_to_string(&mut response));
            match probe {
                Ok(_) => {}
                // A single accepted socket can expire or be reset while
                // startup is still settling, including by whatever briefly
                // held the probed port before this runtime bound it. A runtime
                // exit is checked above; the overall deadline holds.
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock
                    | std::io::ErrorKind::TimedOut | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::BrokenPipe) => {
                    thread::sleep(Duration::from_millis(20));
                    continue;
                }
                Err(error) => return Err(error.into()),
            }
            if let Some((headers, body)) = response.split_once("\r\n\r\n")
                && headers.starts_with("HTTP/1.1 200")
            {
                let value: Value = serde_json::from_str(body)?;
                if value.get("subject_id").and_then(Value::as_str).is_some()
                    && expected_status.is_none_or(|status| value["status"] == status)
                {
                    return Ok(value);
                }
            }
        }
        thread::sleep(Duration::from_millis(20));
    }
    match expected_status {
        Some(status) => anyhow::bail!("runtime UI did not report {status} within {timeout:?}"),
        None => anyhow::bail!("runtime UI readiness deadline exceeded"),
    }
}

fn control(root: &Path, operation: &str, boundary: EntityId) -> Result<Value> {
    let prefix = root
        .parent()
        .context("installation has no parent directory")?
        .join(format!("control-{operation}-{}", EntityId::new()));
    let stdout = prefix.with_extension("stdout");
    let stderr = prefix.with_extension("stderr");
    // Files keep the actual output without an unbounded pipe reader or a
    // full-pipe deadlock while this owner observes the process deadline.
    let mut cli = command(root, "warn");
    cli.arg("runtime").arg(operation);
    if operation == "pause" { cli.arg("--request-id"); }
    let mut process = OwnedRuntime(
        cli
            .arg(boundary.to_string())
            .stdout(Stdio::from(fs::File::create(&stdout)?))
            .stderr(Stdio::from(fs::File::create(&stderr)?))
            .process_group(0)
            .spawn()?,
    );
    let status = match process.wait_for(Duration::from_secs(30)) {
        Ok(status) => status,
        Err(error) => {
            let cleanup = process.kill_and_join();
            return Err(error.context(format!(
                "runtime {operation} deadline; cleanup={cleanup:?}; stderr={}",
                fs::read_to_string(&stderr).unwrap_or_default()
            )));
        }
    };
    ensure!(
        status.success(),
        "runtime {operation} failed: {}",
        fs::read_to_string(&stderr)?
    );
    serde_json::from_slice(&fs::read(&stdout)?)
        .context("runtime control did not return its durable record")
}

fn runtime_log(root: &Path, label: &str) -> String {
    let path = root.join(format!("{label}.log"));
    match fs::read_to_string(&path) {
        Ok(log) => format!("{}:\n{log}", path.display()),
        Err(error) => format!("could not read {}: {error}", path.display()),
    }
}

/// SIGSTOP 会冻结读者。Node 使用 DELETE 日志，普通的写预留仍允许读者进入，
/// 其共享锁会让暂停期间的选举无法提交。按安装许可、Node、Store 的顺序取锁，
/// 等读者退出后再暂停，只把 Store 写事务留给调用方。
fn pause_for_election<'a>(
    runtime: &mut OwnedRuntime,
    data: &Path,
    writer: &'a mut rusqlite::Connection,
) -> Result<(shenko_node::Node, rusqlite::Transaction<'a>)> {
    let permit = shenko_types::installation::InstallationDomain::open(data)?.acquire()?;
    let node_dir = data.join("node");
    let node = shenko_node::Node::open_under(&node_dir, Some(&permit))?;
    let mut connection = rusqlite::Connection::open(node_dir.join("node.sqlite3"))?;
    connection.busy_timeout(Duration::from_secs(30))?;
    let exclusive = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Exclusive)
        .context("could not drain Node readers before SIGSTOP")?;
    writer.busy_timeout(Duration::from_secs(30))?;
    let barrier = writer.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .context("could not acquire the Store writer before SIGSTOP")?;
    runtime.pause()?;
    exclusive.rollback()?;
    Ok((node, barrier))
}

#[test]
fn fenced_dispatcher_park_reopens_the_same_process() -> Result<()> {
    use shenko_types::task::{DispatchEligibility, TaskOwner, TaskState};
    let root = std::env::temp_dir().join(format!("shenko-park-{}", EntityId::new()));
    fs::create_dir(&root)?;
    let data = root.join("installation");
    let mut observer = Observer::new(&root)?;
    let port = TcpListener::bind("127.0.0.1:0")?.local_addr()?.port();
    let mut runtime = start(&root, &data, port, None, observer.address, "park")?;
    let identity = ready(&mut runtime, port).with_context(|| runtime_log(&root, "park"))?;
    observer.requests.recv_timeout(Duration::from_secs(90))?;
    let agent = identity["subject_id"].as_str().context("subject")?.parse()?;
    let store = shenko_store::Store::open(data.join("shenko.db"), data.join("cas"))?;
    let (head, _) = store.load_subject(agent)?;
    let mut task = store.get_task(head.subject_root_task_id)?.context("root task")?;
    task.task_id = EntityId::new();
    task.owner = TaskOwner::Task { id: head.subject_root_task_id };
    task.kind = "fixture.uninstalled".into();
    task.state = TaskState::Pending { checkpoint_ref: None };
    task.dispatch_eligibility = DispatchEligibility::Ready;
    task.memos.clear();
    // 仅在隔离库注入一条待 park 的任务。进程恢复执行时旧任期已失效。
    let mut conn = rusqlite::Connection::open(data.join("shenko.db"))?;
    let (mut node, tx) = pause_for_election(&mut runtime, &data, &mut conn)?;
    tx.execute("INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq) VALUES(?1,?2,?3,?4)",
        rusqlite::params![task.task_id.to_string(), task.record_revision.0, serde_json::to_string(&task)?, task.updated_commit.seq.0])?;
    tx.commit()?;
    node.campaign().context("park fixture election while runtime paused")?;
    drop(node);
    runtime.signal_group(libc::SIGCONT)?;
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let log = runtime_log(&root, "park");
        ensure!(runtime.0.try_wait()?.is_none(), "runtime exited: {log}");
        if log.split_once("reconstructing runtime from durable authority")
            .is_some_and(|(_, after)| after.contains("subject loop started"))
            && store.external_task(task.task_id)?.memos.contains_key("native_park")
        {
            ensure!(log.contains("runtime_authority_fenced") && !log.contains("consumer teardown also failed"), "{log}");
            break;
        }
        ensure!(Instant::now() < deadline, "dispatcher did not recover: {log}");
        thread::sleep(Duration::from_millis(50));
    }
    let mut ui = TcpStream::connect(("127.0.0.1", port))?;
    ui.set_read_timeout(Some(Duration::from_secs(5)))?;
    ui.write_all(b"GET / HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")?;
    let mut response = Vec::new();
    ui.read_to_end(&mut response)?;
    ensure!(response.starts_with(b"HTTP/1.1 200 "));
    runtime.stop()?;
    observer.finish()?;
    drop(store);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn public_start_pause_survives_process_reopen_and_resume_alone_admits_inference() -> Result<()> {
    let root: PathBuf =
        std::env::temp_dir().join(format!("shenko-start-boundary-{}", EntityId::new()));
    fs::create_dir(&root)?;
    // Run the journey's existing process/observer cleanup before export. A
    // failure does not certify cleanup; only actual socket endings are named.
    // Copy only top-level diagnostic files, never the installation.
    let outcome = journey(&root);
    let retained = retain_observation(&root, &outcome);
    match (outcome, retained) {
        (Ok(()), Ok(())) => {
            fs::remove_dir_all(root)?;
            Ok(())
        }
        (Err(error), Ok(())) => Err(error),
        (Ok(()), Err(retention)) => Err(retention),
        (Err(error), Err(retention)) => {
            Err(error.context(format!("diagnostic retention also failed: {retention:#}")))
        }
    }
}

fn retain_observation(root: &Path, outcome: &Result<()>) -> Result<()> {
    let closed = root.join("metadata-cancelled.txt");
    let metadata_connection_end = if closed.exists() {
        Some(fs::read_to_string(&closed)?)
    } else {
        None
    };
    let closed = root.join("inference-cancelled.txt");
    let inference_connection_end = if closed.exists() { Some(fs::read_to_string(&closed)?) } else { None };
    fs::write(
        root.join("result.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "journey_passed":outcome.is_ok(),
            "error":outcome.as_ref().err().map(|error| format!("{error:#}")),
            "source_revision":std::env::var("SHENKO_SOURCE_REVISION").ok(),
            "metadata_connection_end":metadata_connection_end,
            "inference_connection_end":inference_connection_end,
            "remote_completion_claimed":false,
            "model_completion_tested":false,
        }))?,
    )?;
    if let Some(destination) = std::env::var_os("SHENKO_START_BOUNDARY_EVIDENCE") {
        let destination = PathBuf::from(destination);
        fs::create_dir_all(&destination)?;
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                fs::copy(entry.path(), destination.join(entry.file_name()))?;
            }
        }
    }
    Ok(())
}

fn journey(root: &Path) -> Result<()> {
    let data_dir = root.join("installation");
    let mut observer = Observer::new(root)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let boundary = EntityId::new();
    let mut runtime = start(root, &data_dir, port, Some(boundary), observer.address, "first")?;
    let first = ready(&mut runtime, port).with_context(|| runtime_log(root, "first"))?;
    let paused = control(&data_dir, "status", boundary)?;
    ensure!(paused["state"] == "paused" && paused["boundary_at"].is_object());
    let requested_seq = paused["requested_at"]["seq"]
        .as_u64()
        .context("missing request sequence")?;
    let boundary_seq = paused["boundary_at"]["seq"]
        .as_u64()
        .context("missing boundary sequence")?;
    ensure!(
        paused["requested_at"]["ledger_id"] == paused["boundary_at"]["ledger_id"]
            && requested_seq < boundary_seq,
        "startup did not retain the original ordered request/boundary ledger facts"
    );
    ensure!(
        observer.requests.try_recv().is_err(),
        "startup admitted an idle model request before resume"
    );
    runtime.stop().with_context(|| runtime_log(root, "first"))?;
    drop(runtime);

    // The same installed subject and durable pause must also stop cleanly
    // while the real provider's read-only metadata connection is still held.
    observer.hold_next_metadata.store(true, Ordering::Release);
    let mut discovering = start(
        root,
        &data_dir,
        port,
        Some(boundary),
        observer.address,
        "metadata-stopped",
    )?;
    observer
        .held_metadata
        .recv_timeout(Duration::from_secs(30))
        .with_context(|| runtime_log(root, "metadata-stopped"))?;
    ensure!(
        discovering.0.try_wait()?.is_none(),
        "runtime exited before metadata cancellation"
    );
    ensure!(
        TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(200))
            .is_err(),
        "UI started before the held metadata observation completed"
    );
    ensure!(
        observer.closed_metadata.try_recv().is_err(),
        "metadata peer closed before SIGINT"
    );
    discovering
        .stop()
        .with_context(|| runtime_log(root, "metadata-stopped"))?;
    observer
        .closed_metadata
        .recv_timeout(Duration::from_secs(5))
        .with_context(|| runtime_log(root, "metadata-stopped"))?;
    ensure!(
        observer.requests.try_recv().is_err(),
        "metadata cancellation admitted inference"
    );
    let still_paused = control(&data_dir, "status", boundary)?;
    ensure!(
        still_paused["request_id"] == paused["request_id"] && still_paused["state"] == "paused"
    );
    drop(discovering);

    let mut reopened = start(
        root,
        &data_dir,
        port,
        Some(boundary),
        observer.address,
        "restarted",
    )?;
    ensure!(
        ready(&mut reopened, port).with_context(|| runtime_log(root, "restarted"))?["subject_id"]
            == first["subject_id"]
    );
    let rebound = control(&data_dir, "status", boundary)?;
    ensure!(rebound["request_id"] == paused["request_id"] && rebound["state"] == "paused");
    ensure!(
        observer.requests.try_recv().is_err(),
        "reopen admitted inference while the original pause was held"
    );
    let resumed = control(&data_dir, "resume", boundary)?;
    ensure!(resumed["state"] == "resumed" && resumed["closed_at"].is_object());
    // Resume commits before the subject has sealed S0 and passed the broker's
    // durable dispatch fence. Give those writes their own bounded window.
    let body = observer
        .requests
        .recv_timeout(Duration::from_secs(90))
        .context("resumed subject never reached the observed inference POST")
        .with_context(|| runtime_log(root, "restarted"))?;
    let request: Value = serde_json::from_slice(&body)?;
    ensure!(
        request["model"] == "dispatch-observer" && request["stream"] == true,
        "resume did not admit the actual local-provider HTTP request"
    );
    ensure!(observer.closed_inference.try_recv().is_err(), "inference peer closed before SIGINT");
    reopened.stop().with_context(|| runtime_log(root, "restarted"))?;
    observer.closed_inference.recv_timeout(Duration::from_secs(5))
        .with_context(|| runtime_log(root, "restarted"))?;
    drop(reopened);

    let agent: EntityId = first["subject_id"].as_str().context("subject identity")?.parse()?;
    let (request_id, attempt_id, terminal_ref, step_id, committed_step_no) = {
        let store = Arc::new(shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?);
        let (head, step) = store.load_subject(agent)?;
        ensure!(step.state == shenko_types::subject::SubjectStepState::AwaitingModel,
            "shutdown manufactured a committed decision for the held generation");
        let request_id = step.active_request_id.context("held request identity")?;
        let attempt = store.subject_request_attempt(request_id)?.context("held request attempt")?;
        let terminal = attempt.terminal.context("shutdown did not retain original Unknown evidence")?;
        ensure!(terminal.outcome["termination"]["kind"] == "unknown");
        let result_ref = terminal.result_ref.context("original Unknown result seal")?;
        let result: shenko_broker::request::InferenceResult = serde_json::from_slice(&store.cas.read_object(&result_ref.digest)?)?;
        ensure!(result.request_id == request_id && result.termination.kind == shenko_broker::request::TerminationKind::Unknown);
        let provider = shenko_broker::local_provider::LocalModelProvider::new(
            format!("http://{}", observer.address), "dispatch-observer".into());
        let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(provider, 1)?;
        shenko_subject::loop_runner::restore_inference_accounting(&store, agent, &handle)?;
        ensure!(handle.active_count() == 1, "original Unknown debt was absent before any new dispatch");
        fs::write(root.join("inference-shutdown.json"), serde_json::to_vec_pretty(&serde_json::json!({
            "request_id":request_id,"attempt_id":attempt.attempt_id,"termination":result.termination,
            "recovered_compute_debt":handle.active_count(),"remote_stopped":false,"result_ref":result_ref,
        }))?)?;
        (request_id, attempt.attempt_id, result_ref, step.step_id, head.committed_step_no)
    };

    // Reopen the exact uncertain request with its original identity and physical
    // debt restored. The runtime checks the original receipts before admitting a
    // replacement request, which must keep the same sealed step while using a
    // new request identity; the original attempt and Unknown result stay immutable.
    let mut reopened = start(root, &data_dir, port, None, observer.address, "unknown-reopened")?;
    let reopened_self = ready(&mut reopened, port)
        .with_context(|| runtime_log(root, "unknown-reopened"))?;
    ensure!(reopened_self["subject_id"] == first["subject_id"]);
    let body = observer
        .requests
        .recv_timeout(Duration::from_secs(90))
        .context("reopened subject did not admit the reconciled replacement request")
        .with_context(|| runtime_log(root, "unknown-reopened"))?;
    let request: Value = serde_json::from_slice(&body)?;
    ensure!(
        request["model"] == "dispatch-observer" && request["stream"] == true,
        "reopen did not admit the actual local-provider HTTP request"
    );
    let replacement_request_id = {
        let store = shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?;
        let (head, step) = store.load_subject(agent)?;
        ensure!(step.step_id == step_id, "Unknown recovery opened a different subject step");
        ensure!(step.state == shenko_types::subject::SubjectStepState::AwaitingModel,
            "replacement request did not remain in the original sealed step");
        ensure!(head.committed_step_no == committed_step_no,
            "Unknown recovery manufactured a committed S1");
        let replacement = step.active_request_id.context("replacement request identity")?;
        ensure!(replacement != request_id, "Unknown recovery reused the spent request identity");
        replacement
    };
    ensure!(observer.closed_inference.try_recv().is_err(), "replacement peer closed before SIGINT");
    reopened
        .stop()
        .with_context(|| runtime_log(root, "unknown-reopened"))?;
    observer.closed_inference.recv_timeout(Duration::from_secs(5))
        .with_context(|| runtime_log(root, "unknown-reopened"))?;
    drop(reopened);
    let store = shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?;
    let attempt = store.subject_request_attempt(request_id)?.context("original attempt disappeared")?;
    ensure!(attempt.attempt_id == attempt_id && attempt.terminal.and_then(|terminal| terminal.result_ref) == Some(terminal_ref));
    let replacement = store.subject_request_attempt(replacement_request_id)?
        .context("replacement attempt disappeared")?;
    ensure!(replacement.attempt_id != attempt_id, "replacement reused the original attempt");
    ensure!(observer.requests.try_recv().is_err(), "Unknown shutdown admitted another request during reopen");
    drop(store);
    recovery_stop_during_owned_teardown(root, port, &observer)
        .with_context(|| runtime_log(root, "recovery-stopped"))?;
    observer.finish()?;
    drop(observer);
    Ok(())
}

/// Extend the same process journey with failure first, real SIGINT second.
/// The Store transaction only delays physical E1 cleanup; it changes no fact.
fn recovery_stop_during_owned_teardown(root: &Path, port: u16, observer: &Observer) -> Result<()> {
    use std::os::fd::AsRawFd;
    let data_dir = root.join("recovery-installation");
    let label = "recovery-stopped";
    let mut runtime = start(root, &data_dir, port, None, observer.address, label)?;
    let identity = ready(&mut runtime, port)?;
    let agent: EntityId = identity["subject_id"].as_str().context("recovery subject identity")?.parse()?;
    let body = observer.requests.recv_timeout(Duration::from_secs(90))?;
    let request: Value = serde_json::from_slice(&body)?;
    ensure!(request["model"] == "dispatch-observer" && request["stream"] == true);
    let (request_id, attempt_id) = {
        let store = shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?;
        let (_, step) = store.load_subject(agent)?;
        let request_id = step.active_request_id.context("original recovery request")?;
        let attempt = store.subject_request_attempt(request_id)?.context("original recovery attempt")?;
        ensure!(attempt.terminal.is_none(), "held generation already had a terminal receipt");
        (request_id, attempt.attempt_id)
    };
    let mut events = Vec::new();
    let origin = Instant::now();
    let mut observed = |event: &str| -> Result<()> {
        events.push(serde_json::json!({"event":event,"elapsed_ms":origin.elapsed().as_millis()}));
        fs::write(root.join("recovery-stop-order.json"), serde_json::to_vec_pretty(&events)?)?;
        Ok(())
    };
    observed("original_inference_post_held")?;
    let mut writer = rusqlite::Connection::open(data_dir.join("shenko.db"))?;
    let (mut node, barrier) = pause_for_election(&mut runtime, &data_dir, &mut writer)?;
    let term_before = node.current_term()?;
    node.campaign()?;
    let term_after = node.current_term()?;
    ensure!(term_after > term_before, "real election did not change the old runtime's binding");
    drop(node);
    runtime.signal_group(libc::SIGCONT)?;
    observed("authority_changed_and_process_continued")?;
    // Cancellation reports its original request before synchronous error/E1
    // journaling. That journal is deliberately held here; the Tokio HTTP
    // connection driver need not produce physical EOF before it can progress.
    let request_identity = request_id.to_string();
    let cancellation_deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let bytes = fs::read(root.join(format!("{label}.log")))?;
        let log = String::from_utf8_lossy(&bytes);
        ensure!(!log.contains("host shutdown signal observed"),
            "a host signal preceded the controlled authority failure");
        if log.lines().any(|line| line.contains("INFERENCE_OBSERVATION_STOPPED")
            && line.contains(&request_identity)) { break; }
        ensure!(runtime.0.try_wait()?.is_none(), "runtime exited before its failure cancellation was observed");
        ensure!(Instant::now() < cancellation_deadline,
            "original request cancellation was not observed before cleanup SIGINT");
        thread::sleep(Duration::from_millis(10));
    }
    observed("original_request_cancellation_observed_before_sigint")?;
    ensure!(runtime.0.try_wait()?.is_none(), "runtime abandoned its blocked E1 writer");
    runtime.signal_group(libc::SIGINT)?;
    observed("sigint_sent_during_owned_cleanup")?;
    let signal_deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let log = fs::read(root.join(format!("{label}.log")))?;
        if String::from_utf8_lossy(&log).contains("host shutdown signal observed") { break; }
        ensure!(runtime.0.try_wait()?.is_none(), "runtime exited before observing the cleanup signal");
        ensure!(Instant::now() < signal_deadline, "host did not observe SIGINT while its writer was held");
        thread::sleep(Duration::from_millis(10));
    }
    observed("host_stop_latched_before_writer_release")?;
    let directory = fs::File::open(&data_dir)?;
    let locked = unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    ensure!(locked != 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock,
        "installation ownership was released while E1 was still blocked");
    barrier.rollback()?;
    observed("original_e1_writer_released")?;
    observer.closed_inference.recv_timeout(Duration::from_secs(5))
        .context("original HTTP transport did not end after its cleanup writer was released")?;
    observed("original_transport_end_confirmed")?;
    let status = runtime.wait_for(Duration::from_secs(30))?;
    ensure!(!status.success() && status.code().is_some(), "stop erased the original recovery failure: {status}");
    let log = fs::read_to_string(root.join(format!("{label}.log")))?;
    ensure!(log.contains("runtime authority requires reconstruction")
        && log.contains("the reserved Node authority or local writer binding changed"),
        "process did not retain its original typed authority failure");
    ensure!(!log.contains("reconstructing runtime from durable authority")
        && log.matches("Shenko starting").count() == 1,
        "a later incarnation started after the observed cleanup stop");
    ensure!(observer.requests.try_recv().is_err(), "cleanup stop admitted another inference POST");
    ensure!(unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "installation remained locked after all real process workers exited");
    let store = shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?;
    let (_, step) = store.load_subject(agent)?;
    ensure!(step.state == shenko_types::subject::SubjectStepState::AwaitingModel
        && step.active_request_id == Some(request_id), "failure/stop manufactured a completed decision");
    let attempt = store.subject_request_attempt(request_id)?.context("original recovery attempt disappeared")?;
    ensure!(attempt.attempt_id == attempt_id);
    let terminal = attempt.terminal.context("original cancelled transport has no terminal receipt")?;
    let result_ref = terminal.result_ref.context("original Unknown result seal")?;
    let result: shenko_broker::request::InferenceResult = serde_json::from_slice(&store.cas.read_object(&result_ref.digest)?)?;
    ensure!(result.request_id == request_id
        && result.termination.kind == shenko_broker::request::TerminationKind::Unknown,
        "the local cleanup signal relabelled the remote outcome");
    fs::write(root.join("recovery-stop-receipt.json"), serde_json::to_vec_pretty(&serde_json::json!({
        "request_id":request_id,"attempt_id":attempt_id,"term_before":term_before,"term_after":term_after,
        "exit_code":status.code(),"termination":result.termination,"result_ref":result_ref,
        "next_incarnation_started":false,"original_owner_held_until_e1_release":true,
        "remote_stopped":false,"model_completion_tested":false,
    }))?)?;
    observed("original_error_and_unknown_preserved_without_reconstruction")?;
    Ok(())
}

/// A provider that answers every inference POST with one fixed refusal and
/// records exactly what it was asked to do.
struct RefusingObserver {
    address: SocketAddr,
    requests: mpsc::Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<Result<()>>>,
}

impl RefusingObserver {
    fn new(logs: &Path, status_line: &'static str) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let address = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        let (sent, requests) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let stopping = stop.clone();
        let logs = logs.to_path_buf();
        let worker = thread::spawn(move || -> Result<()> {
            let mut number = 0;
            while !stopping.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((stream, _)) => stream,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                };
                stream.set_read_timeout(Some(Duration::from_secs(5)))?;
                let mut wire = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let count = stream.read(&mut buffer)?;
                    if count == 0 {
                        // A client that connects and closes before sending a
                        // complete request is an aborted connection, not a
                        // model request: a metadata probe cancelled while the
                        // runtime is paused, fenced or stopping can close its
                        // freshly connected socket before writing the request.
                        // Ignore it and keep serving real requests.
                        break;
                    }
                    wire.extend_from_slice(&buffer[..count]);
                    let Some(end) = wire.windows(4).position(|bytes| bytes == b"\r\n\r\n") else {
                        continue;
                    };
                    let headers = std::str::from_utf8(&wire[..end])?;
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then_some(value.trim())
                        })
                        .unwrap_or("0")
                        .parse::<usize>()?;
                    if wire.len() < end + 4 + length {
                        continue;
                    }
                    fs::write(logs.join(format!("refusal-{number:03}.request")), &wire)?;
                    number += 1;
                    if headers.starts_with("GET /v1/models ") {
                        let body = r#"{"data":[{"id":"dispatch-observer","max_model_len":65536}]}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        if let Err(error) = stream.write_all(response.as_bytes())
                            && !matches!(
                                error.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            )
                        {
                            return Err(error).context("writing the model discovery response");
                        }
                    } else if headers.starts_with("POST /v1/chat/completions ") {
                        sent.send(wire[end + 4..end + 4 + length].to_vec())?;
                        let body = r#"{"error":{"message":"refused by the observed provider","type":"invalid_request_error"}}"#;
                        let response = format!(
                            "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        stream
                            .write_all(response.as_bytes())
                            .context("writing the provider refusal")?;
                    } else {
                        stream.write_all(
                            b"HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                        )?;
                    }
                    break;
                }
            }
            Ok(())
        });
        Ok(Self {
            address,
            requests,
            stop,
            worker: Some(worker),
        })
    }

    fn finish(&mut self) -> Result<()> {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| anyhow::anyhow!("refusing observer panicked"))??;
        }
        Ok(())
    }
}

impl Drop for RefusingObserver {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("refusing observer cleanup failed: {error:#}");
        }
    }
}

/// A non-429 provider refusal must isolate the subject, never the
/// installation: the process keeps serving, the UI/query surface still
/// answers with the supervisor's own reason, deterministic recovery keeps the
/// original debt, and the refused request stays the only one this
/// installation ever dispatched.
///
/// The primary keeps its listener and original receipt until an owned stop.
/// Count reconstructions only in this live primary. A recovery-only start
/// may legitimately rebuild once when it gains evidence for a primary.
#[test]
fn provider_refusal_isolates_the_subject_without_replaying_the_request() -> Result<()> {
    let root = std::env::temp_dir().join(format!("shenko-refusal-isolation-{}", EntityId::new()));
    fs::create_dir(&root)?;
    let data_dir = root.join("installation");
    let mut observer = RefusingObserver::new(&root, "401 Unauthorized")?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut runtime = start(&root, &data_dir, port, None, observer.address, "refused")?;
    let first = ready(&mut runtime, port).with_context(|| runtime_log(&root, "refused"))?;
    // The real local-provider request is admitted once, and refused.
    let body = observer
        .requests
        .recv_timeout(Duration::from_secs(90))
        .context("the subject never reached the refusing provider")
        .with_context(|| runtime_log(&root, "refused"))?;
    let request: Value = serde_json::from_slice(&body)?;
    ensure!(
        request["model"] == "dispatch-observer" && request["stream"] == true,
        "the refused request was not the real local-provider HTTP request"
    );
    // The installation keeps serving and says why its subject is blocked.
    let blocked = wait_for_self(&mut runtime, port, Duration::from_secs(60), Some("blocked"))
        .with_context(|| runtime_log(&root, "refused"))?;
    ensure!(
        blocked["subject_id"] == first["subject_id"],
        "the blocked installation changed its subject"
    );
    ensure!(
        blocked["status_source"] == "subject supervisor" && blocked["blocked_reason"].is_string(),
        "the UI did not report the supervisor's own block: {blocked}"
    );
    ensure!(
        runtime.0.try_wait()?.is_none(),
        "a provider refusal closed the running installation"
    );
    // A refusal is evidence, not permission to resend.
    let pause = EntityId::new();
    ensure!(control(&data_dir, "pause", pause)?["state"] == "requested");
    for _ in 0..20 {
        let _connection = TcpStream::connect(("127.0.0.1", port))?;
        thread::sleep(Duration::from_millis(250));
    }
    let denied = wait_for_self(&mut runtime, port, Duration::from_secs(5), Some("blocked"))?;
    ensure!(
        denied["blocked_state"]["generation_blocked"] == true
            && denied["blocked_state"]["pause_state"] == "requested"
            && denied["blocked_reason"].as_str().is_some_and(|reason| !reason.contains('{')),
        "{denied}"
    );
    ensure!(control(&data_dir, "resume", pause)?["state"] == "cancelled");
    #[cfg(target_os = "linux")]
    for task in fs::read_dir(format!("/proc/{}/task", runtime.0.id()))? {
        if let Ok(name) = fs::read_to_string(task?.path().join("comm")) {
            // Linux truncates the comm name at 15 bytes.
            ensure!(!name.starts_with("shenko-runtime-"), "retired runtime still joining");
        }
    }
    ensure!(
        observer.requests.try_recv().is_err(),
        "the refused request was replayed while the subject was blocked"
    );
    // The receipt below retains the typed rejection across an ordinary stop.
    runtime.signal_group(libc::SIGINT)?;
    let status = runtime
        .wait_for(Duration::from_secs(30))
        .with_context(|| runtime_log(&root, "refused"))?;
    ensure!(
        status.success(),
        "a model refusal failed the installation: {status}"
    );
    let refused_log = fs::read_to_string(root.join("refused.log"))?;
    let starts = refused_log.lines().filter(|line| {
        line.contains("shenko::runtime_start") && line.contains("subject loop started")
    }).count();
    ensure!(starts == 1, "expected one live incarnation, got {starts}");
    ensure!(refused_log.contains("PROVIDER_REJECTED"), "{refused_log}");
    ensure!(
        !refused_log.contains("reconstructing runtime from durable authority and branch facts"),
        "the live primary reconstructed on model refusal: {refused_log}"
    );
    drop(runtime);

    // The original request keeps its identity and its refusal receipt; no
    // decision or replacement generation was manufactured for it.
    let agent: EntityId = first["subject_id"]
        .as_str()
        .context("subject identity")?
        .parse()?;
    let (request_id, attempt_id, result_ref) = {
        let store = shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?;
        let (_, step) = store.load_subject(agent)?;
        ensure!(
            step.state == shenko_types::subject::SubjectStepState::AwaitingModel,
            "the refusal manufactured a committed decision: {:?}",
            step.state
        );
        let request_id = step.active_request_id.context("refused request identity")?;
        let attempts = store.subject_request_attempts_for_step(agent, step.step_id)?;
        ensure!(
            attempts
                .iter()
                .any(|attempt| attempt.request_id == request_id),
            "the original refusal attempt disappeared"
        );
        ensure!(attempts.len() == 1, "the closed gate admitted an extra attempt");
        let attempt = store
            .subject_request_attempt(request_id)?
            .context("refused request attempt")?;
        let terminal = attempt
            .terminal
            .context("the refusal left no terminal evidence")?;
        let result_ref = terminal.result_ref.context("refusal result seal")?;
        let result: shenko_broker::request::InferenceResult =
            serde_json::from_slice(&store.cas.read_object(&result_ref.digest)?)?;
        ensure!(result.request_id == request_id);
        ensure!(
            result.termination.kind == shenko_broker::request::TerminationKind::TransportRejected,
            "the refusal was not recorded as a transport rejection: {:?}",
            result.termination.kind
        );
        ensure!(
            result.status == shenko_broker::request::InferenceStatus::Rejected { http_status: 401 },
            "the durable receipt is not the observed refusal: {:?}",
            result.status
        );
        (request_id, attempt.attempt_id, result_ref)
    };

    // Deterministic recovery keeps the original debt: reopening the same
    // installation must not resend the refused request.
    let mut reopened = start(&root, &data_dir, port, None, observer.address, "reopened")?;
    ready(&mut reopened, port).with_context(|| runtime_log(&root, "reopened"))?;
    let blocked = wait_for_self(
        &mut reopened,
        port,
        Duration::from_secs(30),
        Some("blocked"),
    )
    .with_context(|| runtime_log(&root, "reopened"))?;
    ensure!(blocked["subject_id"] == first["subject_id"]);
    ensure!(
        blocked["status_source"] == "subject supervisor",
        "the reopened installation did not report the supervisor's block: {blocked}"
    );
    ensure!(
        observer.requests.try_recv().is_err(),
        "reopening replayed the refused request"
    );
    ensure!(runtime_log(&root, "reopened").contains("capacity blocked"));
    reopened.signal_group(libc::SIGINT)?;
    reopened
        .wait_for(Duration::from_secs(30))
        .with_context(|| runtime_log(&root, "reopened"))?;
    drop(reopened);
    let store = shenko_store::Store::open(data_dir.join("shenko.db"), data_dir.join("cas"))?;
    let attempt = store
        .subject_request_attempt(request_id)?
        .context("original attempt disappeared")?;
    ensure!(
        attempt.attempt_id == attempt_id
            && attempt.terminal.and_then(|terminal| terminal.result_ref) == Some(result_ref),
        "reopen replaced the original refusal evidence"
    );
    drop(store);
    observer.finish()?;
    drop(observer);
    fs::remove_dir_all(&root)?;
    Ok(())
}

/// Start an installation with no inference provider at all, so the broker
/// answers in its typed unavailable mode.
fn start_without_model(
    root: &Path,
    data_dir: &Path,
    port: u16,
    label: &str,
) -> Result<OwnedRuntime> {
    let log = fs::File::create(root.join(format!("{label}.log")))?;
    let mut command = command(data_dir, "info");
    command.arg("start").arg("--port").arg(port.to_string());
    Ok(OwnedRuntime(
        command
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log))
            .process_group(0)
            .spawn()?,
    ))
}

/// Provider unavailability is the second class named by issue #325's first
/// item. With no provider configured the installation must still start, keep
/// answering its UI/query surface, stop on request and reopen; what it may not
/// do is close. The observed `/api/self` projection is retained as a receipt
/// so the evidence reports what the installation actually said.
#[test]
fn unavailable_provider_keeps_the_installation_serving() -> Result<()> {
    let root =
        std::env::temp_dir().join(format!("shenko-unavailable-isolation-{}", EntityId::new()));
    fs::create_dir(&root)?;
    let data_dir = root.join("installation");
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut runtime = start_without_model(&root, &data_dir, port, "unavailable")?;
    let first = ready(&mut runtime, port).with_context(|| runtime_log(&root, "unavailable"))?;
    ensure!(
        first["model_configured"] == false,
        "the installation did not report its missing provider: {first}"
    );
    // The subject gets its own bounded window to reach the typed unavailable
    // answer; the query surface must answer throughout it.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut observed = first.clone();
    while Instant::now() < deadline {
        observed = wait_for_self(&mut runtime, port, Duration::from_secs(5), None)
            .with_context(|| runtime_log(&root, "unavailable"))?;
        ensure!(
            runtime.0.try_wait()?.is_none(),
            "an unavailable provider closed the running installation"
        );
        if observed["status"] == "blocked" {
            break;
        }
        thread::sleep(Duration::from_millis(250));
    }
    ensure!(
        observed["status"] == "blocked",
        "the installation never reported a blocked primary: {observed}"
    );
    ensure!(
        observed["subject_id"] == first["subject_id"],
        "the blocked installation changed its subject"
    );
    runtime.signal_group(libc::SIGINT)?;
    let first_status = runtime
        .wait_for(Duration::from_secs(30))
        .with_context(|| runtime_log(&root, "unavailable"))?;
    drop(runtime);

    // Deterministic recovery still serves the same installation.
    let mut reopened = start_without_model(&root, &data_dir, port, "unavailable-reopened")?;
    let again =
        ready(&mut reopened, port).with_context(|| runtime_log(&root, "unavailable-reopened"))?;
    ensure!(
        again["subject_id"] == first["subject_id"],
        "the reopened installation changed its subject"
    );
    reopened.signal_group(libc::SIGINT)?;
    let reopened_status = reopened
        .wait_for(Duration::from_secs(30))
        .with_context(|| runtime_log(&root, "unavailable-reopened"))?;
    drop(reopened);

    // Best effort: a missing evidence directory must never turn an observation
    // into a failure.
    let receipt = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../.ci/evidence/start-boundary"
    );
    let _ = fs::create_dir_all(receipt);
    let _ = fs::write(
        Path::new(receipt).join("unavailable-provider.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "case": "unavailable_provider_keeps_the_installation_serving",
            "first_self": first,
            "observed_self": observed,
            "first_stop_exit": first_status.code(),
            "reopened_stop_exit": reopened_status.code(),
        }))?,
    );
    fs::remove_dir_all(&root)?;
    Ok(())
}

/// A model endpoint can legitimately see a client connect and abort before
/// sending a request: a metadata probe cancelled while the runtime is paused,
/// fenced or stopping closes its freshly connected socket. That aborted
/// connection is not a model request and must not fail the observer or stop
/// it from serving the next real request.
#[test]
fn observer_ignores_aborted_connection_and_keeps_serving() -> Result<()> {
    let root = std::env::temp_dir().join(format!("shenko-observer-abort-{}", EntityId::new()));
    fs::create_dir(&root)?;
    let mut observer = Observer::new(&root)?;

    // A real inference POST is held open by the observer.
    let mut held = TcpStream::connect(observer.address)?;
    let body = br#"{"model":"dispatch-observer"}"#;
    write!(held, "POST /v1/chat/completions HTTP/1.1\r\nhost: localhost\r\ncontent-length: {}\r\n\r\n", body.len())?;
    held.write_all(body)?;
    held.flush()?;
    observer.requests.recv_timeout(Duration::from_secs(5))?;

    // A second client connects and aborts before sending any request bytes.
    // Its connection waits in the accept queue while the POST is held.
    let aborted = TcpStream::connect(observer.address)?;
    drop(aborted);

    // Closing the held POST returns the worker to accept the aborted
    // connection first and then the next real request.
    drop(held);
    observer.closed_inference.recv_timeout(Duration::from_secs(5))?;

    let mut next = TcpStream::connect(observer.address)?;
    next.set_read_timeout(Some(Duration::from_secs(5)))?;
    next.write_all(b"GET /v1/models HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n")?;
    let mut response = String::new();
    next.read_to_string(&mut response)?;
    ensure!(response.starts_with("HTTP/1.1 200 "),
        "observer stopped serving after an aborted connection: {response:?}");

    observer.finish()?;
    fs::remove_dir_all(root)?;
    Ok(())
}
