use super::*;

struct Fixture(PathBuf);
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn runtime() -> Result<Option<(Fixture, ObeliskRuntime)>> {
    let Some(executable) = std::env::var_os("SHENKO_OBELISK_EXECUTABLE") else {
        eprintln!("real Obelisk integration not run: SHENKO_OBELISK_EXECUTABLE is unset");
        return Ok(None);
    };
    let directory =
        std::env::temp_dir().join(format!("shenko-obelisk-proof-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory)?;
    let fixture = Fixture(directory.clone());
    let source_checkout =
        PathBuf::from(std::env::var_os("SHENKO_OBELISK_SOURCE_CHECKOUT").context(
            "SHENKO_OBELISK_SOURCE_CHECKOUT must point to the audited independent source checkout",
        )?);
    let arguments = match std::env::var("SHENKO_OBELISK_ARGUMENTS") {
        Ok(value) => serde_json::from_str(&value)?,
        Err(_) => vec![
            source_checkout
                .join("packages/cli/src/obelisk.ts")
                .to_string_lossy()
                .into_owned(),
        ],
    };
    let mut sources = Vec::new();
    for provider in [
        ObeliskProvider::Codex,
        ObeliskProvider::Omp,
        ObeliskProvider::Pi,
    ] {
        let path = directory.join(provider.as_str());
        std::fs::create_dir_all(&path)?;
        sources.push(ObeliskSourceRoot {
            provider,
            root_label: provider.as_str().into(),
            // Exercise the real index/manifest flow with an equivalent spelling
            // that upstream normalizes before storing its source locators.
            path: if provider == ObeliskProvider::Pi {
                PathBuf::from(format!("{}//./pi", directory.display()))
            } else {
                path
            },
        });
    }
    Ok(Some((
        fixture,
        ObeliskRuntime::new(ObeliskConfig {
            executable: executable.into(),
            source_checkout,
            arguments,
            index_home: directory.join("index"),
            source_instance: "proof-logical-origin".into(),
            sources,
            limits: ObeliskLimits::default(),
        })?,
    )))
}

fn write_jsonl(path: &Path, records: &[Value]) -> Result<()> {
    std::fs::create_dir_all(path.parent().context("fixture file has no parent")?)?;
    let bytes = records
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    std::fs::write(path, bytes)?;
    Ok(())
}

fn successful(observation: ObeliskObservation) -> Result<Value> {
    ensure!(
        observation.status == ObeliskRunStatus::Succeeded,
        "real CLI query failed: {observation:?}"
    );
    ensure!(
        observation.process.started
            && observation.process.reaped
            && observation.process.readers_drained
            && observation.process.readers_joined,
        "CLI lifetime is not settled"
    );
    observation.data.context("successful response has no data")
}

fn run_scenario(future: impl std::future::Future<Output = Result<()>>) -> Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(future)
}

#[test]
fn source_root_trim_rewrite_is_rejected_before_index_preparation() -> Result<()> {
    let directory =
        std::env::temp_dir().join(format!("shenko-obelisk-trim-{}", uuid::Uuid::new_v4()));
    let source_checkout = directory.join("upstream");
    let mut config = ObeliskConfig {
        executable: directory.join("node"),
        arguments: vec![
            source_checkout
                .join("packages/cli/src/obelisk.ts")
                .to_string_lossy()
                .into_owned(),
        ],
        source_checkout,
        index_home: directory.join("index"),
        source_instance: "trim-rejection".into(),
        sources: vec![ObeliskSourceRoot {
            provider: ObeliskProvider::Pi,
            root_label: "pi".into(),
            path: directory.join("pi"),
        }],
        limits: ObeliskLimits::default(),
    };
    // Configuration remains valid while the local installation/source is gone.
    ObeliskRuntime::new(config.clone())?;
    config
        .sources
        .first_mut()
        .context("fixture source root is missing")?
        .path
        .as_mut_os_string()
        .push(" \u{feff}");
    let error = ObeliskRuntime::new(config)
        .err()
        .context("upstream would trim this source root to a different directory")?;
    ensure!(
        error.to_string().contains("upstream whitespace trimming"),
        "unexpected configuration failure: {error:#}"
    );
    assert!(!directory.exists(), "validation must not prepare an index");
    Ok(())
}

#[test]
fn real_cli_history_preserves_source_locators_and_reads_beyond_projection() -> Result<()> {
    run_scenario(history_source_flow())
}

async fn history_source_flow() -> Result<()> {
    let Some((fixture, runtime)) = runtime()? else {
        return Ok(());
    };
    let long_text = format!("{}🚀原文尾部不能丢", "前".repeat(12_000));
    let pi_path = fixture.0.join("pi/project/session.jsonl");
    let time = "2026-11-15T00:00:00.000Z";
    let pi_records = [
        json!({"type":"session","version":3,"id":"proof-pi","timestamp":time,"cwd":"/proof/project"}),
        json!({"type":"message","id":"m1","parentId":null,"timestamp":time,"message":{"role":"user","content":[{"type":"text","text":"上次权限认证故障最后修改了哪些文件"}],"timestamp":1794700800000_u64}}),
        json!({"type":"message","id":"m2","parentId":"m1","timestamp":"2026-11-15T00:00:01.000Z","message":{"role":"assistant","content":[{"type":"text","text":long_text}],"timestamp":1794700801000_u64}}),
    ];
    write_jsonl(&pi_path, &pi_records)?;
    let mut omp_records = pi_records.clone();
    omp_records[0]["id"] = json!("proof-omp");
    write_jsonl(&fixture.0.join("omp/project/session.jsonl"), &omp_records)?;
    let codex_id = "019e8951-3e7d-7343-a3e3-05bff48a317d";
    write_jsonl(
        &fixture
            .0
            .join(format!("codex/sessions/rollout-{codex_id}.jsonl")),
        &[
            json!({"type":"session_meta","timestamp":time,"payload":{"id":codex_id,"cwd":"/proof/project","timestamp":time,"cli_version":"proof"}}),
            json!({"type":"event_msg","timestamp":time,"payload":{"type":"user_message","message":"source evidence"}}),
        ],
    )?;
    let before = std::fs::read(&pi_path)?;
    let cancel = CancellationToken::new();
    let sessions = successful(
        runtime
            .execute(
                ObeliskQuery::Sessions {
                    provider: None,
                    limit: 20,
                },
                cancel.clone(),
            )
            .await?,
    )?;
    assert_eq!(sessions.as_array().context("sessions shape")?.len(), 3);
    let pi_id = sessions
        .as_array()
        .context("sessions shape")?
        .iter()
        .find(|row| row["source"] == "pi")
        .context("missing Pi session")?["id"]
        .as_str()
        .context("Pi session id is not a string")?
        .to_owned();
    let found = successful(
        runtime
            .execute(
                ObeliskQuery::Search {
                    query: "权限认证".into(),
                    provider: Some(ObeliskProvider::Pi),
                    session_id: None,
                    project_path: None,
                    after: None,
                    before: None,
                    limit: 20,
                    include_inactive: false,
                    literal_fallback: true,
                },
                cancel.clone(),
            )
            .await?,
    )?;
    assert_eq!(found["mode"], "literal_index_fallback");
    assert!(
        !found["hits"]
            .as_array()
            .context("search hits shape")?
            .is_empty()
    );
    assert_eq!(found["full_original_coverage"], false);
    let manifest = runtime
        .execute(
            ObeliskQuery::Manifest {
                after_path: None,
                limit: 20,
            },
            cancel.clone(),
        )
        .await?;
    assert_eq!(manifest.status, ObeliskRunStatus::Succeeded, "{manifest:?}");
    assert_eq!(manifest.source_manifests.len(), 3);
    let source = manifest
        .source_manifests
        .iter()
        .find(|source| source.provider == ObeliskProvider::Pi)
        .context("Pi source manifest is missing")?;
    assert_eq!(source.local_path, pi_path);
    assert_eq!(source.observed_size, Some(before.len() as u64));
    assert_eq!(source.indexed_complete, None);
    assert!(source.source_key.starts_with("session:"));
    let messages = successful(
        runtime
            .execute(
                ObeliskQuery::Messages {
                    session_id: pi_id,
                    cursor: None,
                    limit: 20,
                    include_inactive: false,
                },
                cancel.clone(),
            )
            .await?,
    )?;
    let row = messages["messages"]
        .as_array()
        .context("messages shape")?
        .last()
        .context("Pi message list is empty")?;
    assert!(
        !row["text"]
            .as_str()
            .context("message text is not a string")?
            .contains("原文尾部")
    );
    let message_uuid = row["uuid"]
        .as_str()
        .context("message uuid is not a string")?
        .to_owned();
    let mut offset = 0;
    let mut raw = String::new();
    loop {
        let page = successful(
            runtime
                .execute(
                    ObeliskQuery::RawPage {
                        message_uuid: message_uuid.clone(),
                        offset_utf16: offset,
                        limit_utf16: 4096,
                        include_inactive: false,
                    },
                    cancel.clone(),
                )
                .await?,
        )?;
        assert_eq!(page["status"], "available");
        raw.push_str(
            page["text"]
                .as_str()
                .context("raw page text is not a string")?,
        );
        match page["next_offset_utf16"].as_u64() {
            Some(next) => {
                ensure!(next > offset as u64, "raw pagination did not advance");
                offset = next as usize;
            }
            None => break,
        }
    }
    let recovered: Value = serde_json::from_str(&raw)?;
    assert_eq!(recovered["content"][0]["text"], long_text);
    assert_eq!(
        std::fs::read(&pi_path)?,
        before,
        "queries must not rewrite provider history"
    );
    std::fs::remove_file(&pi_path)?;
    let gone = successful(
        runtime
            .execute(
                ObeliskQuery::RawPage {
                    message_uuid,
                    offset_utf16: 0,
                    limit_utf16: 4096,
                    include_inactive: false,
                },
                cancel,
            )
            .await?,
    )?;
    assert_eq!(gone["status"], "source_unavailable");
    Ok(())
}

#[test]
fn real_cli_async_script_is_stopped_by_host_deadline_and_readers_join() -> Result<()> {
    run_scenario(asynchronous_deadline_flow())
}

async fn asynchronous_deadline_flow() -> Result<()> {
    let Some((_fixture, initial)) = runtime()? else {
        return Ok(());
    };
    // Establish that the real CLI, configuration and index work before testing
    // a promise whose asynchronous timer outlives node:vm's synchronous scope.
    successful(
        initial
            .execute(
                ObeliskQuery::Script {
                    script: "return {ready:true};".into(),
                },
                CancellationToken::new(),
            )
            .await?,
    )?;
    let mut config = initial.config().clone();
    config.limits.timeout_ms = 7_000;
    let runtime = ObeliskRuntime::new(config)?;
    let start = tokio::time::Instant::now();
    let stopped = runtime
        .execute(
            ObeliskQuery::Script {
                script:
                    "console.error('shenko_async_timer_entered'); await new Promise(resolve => setTimeout(resolve, 60000)); return {late:true};"
                        .into(),
            },
            CancellationToken::new(),
        )
        .await?;
    assert_eq!(stopped.status, ObeliskRunStatus::TimedOut, "{stopped:?}");
    assert!(
        stopped.process.started && stopped.process.termination_requested && stopped.process.reaped
    );
    assert!(stopped.process.readers_joined && stopped.process.readers_drained);
    assert!(
        stopped
            .process
            .stderr
            .contains("shenko_async_timer_entered"),
        "deadline expired before the asynchronous script was exercised: {stopped:?}"
    );
    assert!(stopped.data.is_none());
    assert!(start.elapsed() < Duration::from_secs(12));
    Ok(())
}

// ---------------------------------------------------------------------------
// Offline process-bridge regression suite.
//
// The scenarios above need an audited upstream checkout and a real Node CLI.
// These execute the same host bridge against a local fixture program instead,
// so deadline, cancellation, output budget, argument-vector, Node env scrub,
// and owned-process cleanup behavior are covered on every machine, with no
// network and no Node.
// ---------------------------------------------------------------------------
#[cfg(unix)]
mod offline {
    use super::*;
    use std::ffi::OsString;
    use std::sync::Mutex;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    struct EnvSentinelGuard {
        saved: Vec<(&'static str, Option<OsString>)>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvSentinelGuard {
        fn set(entries: &[(&'static str, &str)]) -> Self {
            let lock = ENV_LOCK.lock().unwrap_or_else(|poison| poison.into_inner());
            let mut saved = Vec::with_capacity(entries.len());
            for &(key, value) in entries {
                saved.push((key, std::env::var_os(key)));
                // SAFETY: serialized by ENV_LOCK for this test scope and restored on Drop.
                unsafe { std::env::set_var(key, value) };
            }
            Self { saved, _lock: lock }
        }
    }

    impl Drop for EnvSentinelGuard {
        fn drop(&mut self) {
            for (key, previous) in self.saved.drain(..).rev() {
                // SAFETY: ENV_LOCK is still held while restoring test sentinels.
                unsafe {
                    match previous {
                        Some(value) => std::env::set_var(key, value),
                        None => std::env::remove_var(key),
                    }
                }
            }
        }
    }

    fn offline_bridge(body: &str) -> Result<(Fixture, ObeliskRuntime)> {
        let directory =
            std::env::temp_dir().join(format!("shenko-obelisk-bridge-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory)?;
        let fixture = Fixture(directory.clone());
        let source_checkout = directory.join("upstream");
        let entrypoint = source_checkout.join("packages/cli/src/obelisk.ts");
        std::fs::create_dir_all(entrypoint.parent().context("entrypoint has no parent")?)?;
        // The fixture stands in for the audited CLI: it validates the exact argument
        // vector the host composes, emits presence-only markers (never raw env values)
        // for OBELISK_HOME and the scrubbed Node variables, then runs the scenario body.
        std::fs::write(
            &entrypoint,
            format!(
                // /bin/sh <entrypoint> --query <path>: the entrypoint is $0, so the
                // host-composed vector contributes exactly two positional arguments.
                "#!/bin/sh\nset -eu\nif [ \"$#\" -ne 2 ] || [ \"$1\" != \"--query\" ]; then echo \"unexpected argv: $*\" >&2; exit 64; fi\nif [ -z \"${{OBELISK_HOME:-}}\" ]; then echo 'OBELISK_HOME is unset' >&2; exit 65; fi\nprintf 'env_check:obelisk_home=%s,node_options=%s,node_path=%s\\n' \"${{OBELISK_HOME:+set}}\" \"${{NODE_OPTIONS:+set}}\" \"${{NODE_PATH:+set}}\" >&2\n{body}\n"
            ),
        )?;
        let source_root = directory.join("pi");
        std::fs::create_dir_all(&source_root)?;
        let runtime = ObeliskRuntime::new(ObeliskConfig {
            executable: PathBuf::from("/bin/sh"),
            arguments: vec![entrypoint.to_string_lossy().into_owned()],
            source_checkout,
            index_home: directory.join("index"),
            source_instance: "offline-bridge".into(),
            sources: vec![ObeliskSourceRoot {
                provider: ObeliskProvider::Pi,
                root_label: "pi".into(),
                path: source_root,
            }],
            limits: ObeliskLimits::default(),
        })?;
        Ok((fixture, runtime))
    }

    fn offline_proof(runtime: &ObeliskRuntime) -> ObeliskInstallationProof {
        ObeliskInstallationProof {
            repository: "offline-fixture".into(),
            revision: "offline".into(),
            source_checkout: runtime.config().source_checkout.clone(),
            manifest_digest: "offline".into(),
            verified_files: 0,
            contract: "offline-process-bridge".into(),
        }
    }

    async fn run_offline(
        runtime: &ObeliskRuntime,
        query: ObeliskQuery,
        cancellation: CancellationToken,
    ) -> Result<ObeliskObservation> {
        let script = runtime.script(&query)?;
        runtime
            .execute_verified(query, script, offline_proof(runtime), cancellation)
            .await
    }

    fn offline_query() -> ObeliskQuery {
        ObeliskQuery::Search {
            query: "offline-bridge".into(),
            provider: None,
            session_id: None,
            project_path: None,
            after: None,
            before: None,
            limit: 1,
            include_inactive: false,
            literal_fallback: false,
        }
    }

    /// Check whether `pid` is gone (absent or already terminated zombie/dead).
    /// Fails on unexpected read/parse/probe errors instead of silently treating
    /// missing procfs or I/O errors as proof of process termination.
    #[cfg(target_os = "linux")]
    fn process_gone(pid: u32) -> Result<bool> {
        let path = format!("/proc/{pid}/stat");
        let stat = match std::fs::read_to_string(&path) {
            Ok(stat) => stat,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(error).with_context(|| format!("read {path}")),
        };
        let state = stat
            .rsplit_once(')')
            .and_then(|(_, rest)| rest.split_whitespace().next())
            .with_context(|| format!("malformed procfs stat for pid {pid}"))?;
        Ok(matches!(state, "Z" | "X"))
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    fn process_gone(pid: u32) -> Result<bool> {
        let output = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", &pid.to_string()])
            .output()
            .with_context(|| format!("probe process liveness via ps for pid {pid}"))?;
        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            if stdout.trim().is_empty() {
                return Ok(true);
            }
            anyhow::bail!("ps failed for pid {pid}: {}", String::from_utf8_lossy(&output.stderr));
        }
        let state = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if state.is_empty() {
            return Ok(true);
        }
        Ok(state.starts_with('Z') || state.starts_with('X'))
    }

    async fn await_gone(pids: &[u32]) -> Result<bool> {
        for _ in 0..40 {
            let mut all_gone = true;
            for &pid in pids {
                if !process_gone(pid)? {
                    all_gone = false;
                    break;
                }
            }
            if all_gone {
                return Ok(true);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        Ok(false)
    }

    // Publish both PIDs atomically via rename so readers never observe an empty
    // or half-written pids.txt file.
    const SLOW_BODY: &str = "sleep 60 &\nchild=$!\nprintf '%s %s\\n' \"$$\" \"$child\" > \"$OBELISK_HOME/pids.tmp\"\nmv \"$OBELISK_HOME/pids.tmp\" \"$OBELISK_HOME/pids.txt\"\nwait \"$child\"";

    #[test]
    fn offline_bridge_success_keeps_explicit_argv_and_scrubs_node_env() -> Result<()> {
        let _env_guard = EnvSentinelGuard::set(&[
            ("NODE_OPTIONS", "--shenko-offline-sentinel-node-options"),
            ("NODE_PATH", "/shenko-offline-sentinel-node-path"),
        ]);
        run_scenario(async {
            let (_fixture, runtime) = offline_bridge(
                "printf '%s' '{\"schema_version\":1,\"data\":{\"ok\":true},\"index_observation\":{\"refresh_complete\":true}}'",
            )?;
            let observation =
                run_offline(&runtime, offline_query(), CancellationToken::new()).await?;
            assert_eq!(
                observation.status,
                ObeliskRunStatus::Succeeded,
                "{observation:?}"
            );
            assert_eq!(observation.data, Some(json!({"ok": true})));
            assert!(observation.process.started && observation.process.reaped);
            assert!(observation.process.readers_joined && observation.process.readers_drained);
            assert!(!observation.process.stdout_truncated && !observation.process.stderr_truncated);
            assert!(!observation.process.custom_script_host_authority);
            // No shell: the host passes an explicit vector, and the query travels as
            // a file path rather than as interpolated command text.
            let arguments = &observation.process.arguments;
            assert_eq!(arguments.len(), 3, "{arguments:?}");
            assert_eq!(arguments[1], "--query");
            let query_path = PathBuf::from(&arguments[2]);
            assert!(query_path.starts_with(&observation.process.index_home));
            assert!(
                !query_path.exists(),
                "the query file must not survive the observation"
            );
            // OBELISK_HOME is injected and pre-set NODE_OPTIONS / NODE_PATH sentinels
            // are stripped before spawn, verified via presence-only markers without
            // dumping ambient environment values.
            assert!(
                observation
                    .process
                    .stderr
                    .contains("env_check:obelisk_home=set,node_options=,node_path="),
                "{}",
                observation.process.stderr
            );
            assert!(!observation.process.stderr.contains("shenko-offline-sentinel"));
            Ok(())
        })
    }

    #[test]
    fn offline_bridge_deadline_terminates_and_reaps_the_whole_process_group() -> Result<()> {
        run_scenario(async {
            let (_fixture, runtime) = offline_bridge(SLOW_BODY)?;
            let mut config = runtime.config().clone();
            // The deadline must outlast fixture start-up (which writes its process
            // group) yet stay far below the wall clock the assertion allows.
            config.limits.timeout_ms = 2_000;
            config.limits.drain_timeout_ms = 3_000;
            let runtime = ObeliskRuntime::new(config)?;
            let started = tokio::time::Instant::now();
            let observation =
                run_offline(&runtime, offline_query(), CancellationToken::new()).await?;
            assert_eq!(
                observation.status,
                ObeliskRunStatus::TimedOut,
                "{observation:?}"
            );
            assert!(observation.process.started && observation.process.termination_requested);
            assert!(observation.process.reaped, "{observation:?}");
            assert!(observation.process.readers_joined && observation.process.readers_drained);
            assert!(observation.data.is_none());
            assert!(started.elapsed() < Duration::from_secs(12));
            let recorded =
                std::fs::read_to_string(observation.process.index_home.join("pids.txt"))?;
            let pids: Vec<u32> = recorded
                .split_whitespace()
                .map(|pid| pid.parse().context("fixture pid is not numeric"))
                .collect::<Result<_>>()?;
            assert_eq!(pids.len(), 2, "fixture did not record its process group");
            assert!(
                await_gone(&pids).await?,
                "deadline left live processes behind: {pids:?}"
            );
            Ok(())
        })
    }

    #[test]
    fn offline_bridge_cancellation_terminates_and_reaps_a_running_query() -> Result<()> {
        run_scenario(async {
            let (_fixture, runtime) = offline_bridge(SLOW_BODY)?;
            let cancellation = CancellationToken::new();
            let trigger = cancellation.clone();
            // Cancel only once the fixture has atomically published both PIDs in
            // pids.txt, so the assertion measures process-group cleanup rather than
            // a start race.
            let recorded = runtime.config().index_home.join("pids.txt");
            tokio::spawn(async move {
                for _ in 0..400 {
                    if let Ok(text) = std::fs::read_to_string(&recorded)
                        && text.split_whitespace().count() == 2
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                trigger.cancel();
            });
            let observation = run_offline(&runtime, offline_query(), cancellation).await?;
            assert_eq!(
                observation.status,
                ObeliskRunStatus::Cancelled,
                "{observation:?}"
            );
            assert!(observation.process.started && observation.process.termination_requested);
            assert!(observation.process.reaped, "{observation:?}");
            assert!(observation.process.readers_joined && observation.process.readers_drained);
            let recorded =
                std::fs::read_to_string(observation.process.index_home.join("pids.txt"))?;
            let pids: Vec<u32> = recorded
                .split_whitespace()
                .map(|pid| pid.parse().context("fixture pid is not numeric"))
                .collect::<Result<_>>()?;
            assert_eq!(
                pids.len(),
                2,
                "fixture did not record both shell and descendant pids before cancellation"
            );
            assert!(
                await_gone(&pids).await?,
                "cancellation left live processes behind: {pids:?}"
            );
            Ok(())
        })
    }

    #[test]
    fn offline_bridge_cancellation_before_dispatch_writes_nothing_and_starts_nothing() -> Result<()>
    {
        run_scenario(async {
            let (_fixture, runtime) = offline_bridge(SLOW_BODY)?;
            let cancellation = CancellationToken::new();
            cancellation.cancel();
            let observation = run_offline(&runtime, offline_query(), cancellation).await?;
            assert_eq!(
                observation.status,
                ObeliskRunStatus::Cancelled,
                "{observation:?}"
            );
            assert!(!observation.process.index_preparation_started);
            assert!(!observation.process.started && observation.process.pid.is_none());
            assert!(
                !runtime.config().index_home.exists(),
                "a cancelled query must not prepare an index"
            );
            Ok(())
        })
    }

    #[test]
    fn offline_bridge_output_budget_stops_a_flooding_process_and_keeps_a_bounded_prefix()
    -> Result<()> {
        run_scenario(async {
            let (_fixture, runtime) =
                offline_bridge("head -c 8192 /dev/zero | tr '\\0' 'a'\nsleep 60")?;
            let mut config = runtime.config().clone();
            config.limits.stdout_bytes = 4096;
            config.limits.timeout_ms = 10_000;
            let runtime = ObeliskRuntime::new(config)?;
            let observation =
                run_offline(&runtime, offline_query(), CancellationToken::new()).await?;
            assert_eq!(
                observation.status,
                ObeliskRunStatus::OutputLimit,
                "{observation:?}"
            );
            assert!(observation.process.stdout_truncated);
            assert!(observation.process.termination_requested && observation.process.reaped);
            assert!(observation.process.readers_joined && observation.process.readers_drained);
            let encoded = observation
                .process
                .stdout_base64
                .context("truncated stdout prefix was not retained")?;
            use base64::Engine as _;
            let captured = base64::engine::general_purpose::STANDARD.decode(encoded)?;
            assert_eq!(
                captured.len(),
                4096,
                "truncated prefix must match configured stdout budget"
            );
            assert!(captured.iter().all(|&byte| byte == b'a'));
            Ok(())
        })
    }

    #[test]
    fn public_execute_refuses_an_unverified_source_before_any_index_write() -> Result<()> {
        run_scenario(async {
            let (_fixture, runtime) = offline_bridge(SLOW_BODY)?;
            let error = runtime
                .execute(offline_query(), CancellationToken::new())
                .await
                .err()
                .context("an unauthenticated upstream must not be dispatched")?;
            assert!(
                error.to_string().contains("preflight"),
                "unexpected failure: {error:#}"
            );
            assert!(
                !runtime.config().index_home.exists(),
                "source authentication must precede index preparation"
            );
            Ok(())
        })
    }
}
