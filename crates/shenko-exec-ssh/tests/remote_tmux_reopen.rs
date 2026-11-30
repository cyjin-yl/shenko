//! Real OpenSSH + Linux /proc + a newly owned tmux socket. Opt in with:
//! SHENKO_TMUX_SSH_TARGET=user@host:port
//! SHENKO_TMUX_SSH_KNOWN_HOSTS=/absolute/public-known-hosts
//! SHENKO_TMUX_SSH_KEY=/absolute/authorized-private-key
//! Optional finite observation budgets: SHENKO_TMUX_SSH_COMMAND_TIMEOUT_SECS
//! (default 120, maximum 300) and SHENKO_TMUX_FIXTURE_TIMEOUT_SECS
//! (default 900, maximum 3600). Use an owned SSD-backed TMPDIR for the local
//! Store on slow hosts; the remote socket and identity checks are unchanged.
//! Both success and failure retain the local Store and JSON observations under
//! the printed evidence directory, including a summary.json for CI collection.
//! SHENKO_TMUX_EVIDENCE_ROOT overrides TMPDIR for retained UUID directories;
//! configuring this root requires the SSH target, so CI cannot silently skip.
//!
//! Creates only its UUID socket and interactive bash/cat pane, then removes that server. It
//! never enumerates or sends input to an existing user pane. This proves
//! incarnation recovery, not a real coding agent's question/answer result.
#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use shenko_exec_ssh::{SshExecutor, SshTarget, TmuxSeat, TmuxSocket,
    seat::runtime::{SeatRuntime, TmuxAttachRequest}};
use shenko_store::{SeatLocation, Store};
use shenko_types::{commit::CommitRef, ids::*, store::WriteBatch, task::TaskRecord};
use std::{path::PathBuf, sync::Arc, time::{Duration, Instant}};

fn budget(name: &str, default: u64, maximum: u64) -> Result<u64> {
    let seconds = match std::env::var(name) {
        Ok(value) => value.parse::<u64>()?,
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => return Err(error.into()),
    };
    ensure!(seconds > 0 && seconds <= maximum, "{name} must be between 1 and {maximum} seconds");
    Ok(seconds)
}

struct RemoteFixture {
    executor: SshExecutor,
    root: PathBuf,
    command_seconds: u64,
}

impl RemoteFixture {
    async fn remote(&self, stage: &str, command: &str) -> Result<String> {
        // A timeout can outlive the local SSH process. Retain the ORIGINAL
        // execution id/outcome before any independent read-only reconciliation.
        std::fs::write(self.root.join(format!("{stage}.request.json")), serde_json::to_vec_pretty(
            &serde_json::json!({"command":command,"timeout_seconds":self.command_seconds}))?)?;
        let started = Instant::now();
        let result = self.executor.run_with_timeout(command, self.command_seconds).await;
        let observation = match &result {
            Ok(result) => serde_json::json!({"result":result,"elapsed_ms":started.elapsed().as_millis()}),
            Err(error) => serde_json::json!({"transport_error":format!("{error:#}"),"elapsed_ms":started.elapsed().as_millis()}),
        };
        std::fs::write(self.root.join(format!("{stage}.result.json")), serde_json::to_vec_pretty(&observation)?)?;
        let result = result?;
        ensure!(result.success(), "owned SSH fixture {stage} failed: {result:?}");
        Ok(result.stdout)
    }

    async fn cleanup(&self, tmux: &str, socket_path: &str) -> Result<()> {
        // The first new-session can finish AFTER its local SSH deadline and
        // AFTER an initial cleanup sees no socket. Never repeat new-session,
        // and never interpret that first absence as remote termination.
        let deadline = Instant::now() + Duration::from_secs(self.command_seconds * 2);
        let mut observation = 0;
        let (server_pid, start_ticks, boot) = loop {
            ensure!(Instant::now() < deadline,
                "owned setup remains unresolved: no original server was observed; retain the target/socket and do not replay setup");
            let value = self.remote(&format!("cleanup-observe-{observation}"), &format!(r#"
if [ ! -S '{socket_path}' ]; then printf 'absent\n'; exit 0; fi
server=$({tmux} display-message -p '#{{pid}}') || exit $?
case "$server" in ''|*[!0-9]*|0) exit 65;; esac
stat=$(cat "/proc/$server/stat") || exit $?
tail=${{stat##*) }}
set -f
set -- $tail
[ "$#" -ge 20 ] || exit 65
shift 19
boot=$(cat /proc/sys/kernel/random/boot_id) || exit $?
printf 'present|%s|%s|%s\n' "$server" "$1" "$boot"
"#)).await?;
            observation += 1;
            if value.trim() == "absent" {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            let fields: Vec<_> = value.trim().split('|').collect();
            ensure!(fields.len() == 4 && fields[0] == "present", "invalid owned server observation");
            let server: u32 = fields[1].parse()?;
            let ticks: u64 = fields[2].parse()?;
            ensure!(server > 0 && ticks > 0 && fields[3].len() == 36
                && fields[3].bytes().all(|byte| byte.is_ascii_hexdigit() || byte == b'-'),
                "invalid owned server process token");
            break (server, ticks, fields[3].to_owned());
        };
        // Exactly one cleanup attempt, fenced by the observed original server.
        // If its SSH result is Unknown, subsequent commands only observe.
        let cleanup = self.remote("cleanup-kill", &format!(r#"set -eu
[ "$(cat /proc/sys/kernel/random/boot_id)" = '{boot}' ]
[ "$({tmux} display-message -p '#{{pid}}')" = '{server_pid}' ]
stat=$(cat /proc/{server_pid}/stat)
tail=${{stat##*) }}
set -f
set -- $tail
[ "$#" -ge 20 ]
shift 19
[ "$1" = '{start_ticks}' ]
{tmux} kill-server
"#)).await;
        if let Err(error) = &cleanup {
            eprintln!("owned cleanup command has no successful receipt; observe original server without replay: {error:#}");
        }
        loop {
            ensure!(Instant::now() < deadline, "owned cleanup has no observed termination; retain original process token");
            let state = self.remote(&format!("cleanup-stopped-{observation}"), &format!(r#"
current_boot=$(cat /proc/sys/kernel/random/boot_id) || exit $?
if [ "$current_boot" != '{boot}' ]; then
    printf 'remote-boot-changed\n'; exit 0
fi
if [ -d /proc/{server_pid} ]; then
    stat=$(cat /proc/{server_pid}/stat) || exit $?
    case "$stat" in '{server_pid} ('*') '*) ;; *) exit 65;; esac
    tail=${{stat##*) }}
    set -f
    set -- $tail
    [ "$#" -ge 20 ] || exit 65
    state=$1
    shift 19
    [ "${{#state}}" -eq 1 ] || exit 65
    case "$1" in ''|*[!0-9]*) exit 65;; esac
    if [ "$1" = '{start_ticks}' ] && [ "$state" != Z ] && [ "$state" != X ]; then
        printf 'original-server-alive\n'; exit 0
    fi
fi
# tmux can leave its filesystem socket after the original process exits.
# Require the kernel table to be readable and well formed, and compare the
# complete generated path. A stale file is retained, never unlinked here.
socket_state=$(awk -v expected='{socket_path}' '
NR == 1 {{
    if (NF != 8 || $1 != "Num" || $2 != "RefCount" || $3 != "Protocol" ||
        $4 != "Flags" || $5 != "Type" || $6 != "St" || $7 != "Inode" || $8 != "Path") {{
        invalid = 1; exit 65
    }}
    header = 1; next
}}
{{
    if (NF < 7 || $1 !~ /^[[:xdigit:]]+:$/ || $2 !~ /^[[:xdigit:]]+$/ ||
        $3 !~ /^[[:xdigit:]]+$/ || $4 !~ /^[[:xdigit:]]+$/ ||
        $5 !~ /^[[:xdigit:]]+$/ || $6 !~ /^[[:xdigit:]]+$/ || $7 !~ /^[0-9]+$/) {{
        invalid = 1; exit 65
    }}
    # The UUID path contains no whitespace; additional pathname fields mean
    # a different path, even if one component happens to equal expected.
    if (NF == 8 && $8 == expected) active = 1
}}
END {{
    if (!header || invalid) exit 65
    if (active) print "active"; else print "absent"
}}
' /proc/net/unix) || exit $?
case "$socket_state" in
    active) printf 'kernel-socket-still-present\n';;
    absent)
        if [ -L '{socket_path}' ]; then exit 65
        elif [ -S '{socket_path}' ]; then printf 'stopped-stale-socket\n'
        elif [ -e '{socket_path}' ]; then exit 65
        else printf 'stopped\n'; fi;;
    *) exit 65;;
esac
"#)).await?;
            observation += 1;
            if matches!(state.trim(), "stopped" | "stopped-stale-socket") {
                let stale_socket = state.trim() == "stopped-stale-socket";
                std::fs::write(self.root.join("cleanup.json"), serde_json::to_vec_pretty(&serde_json::json!({
                    "server_pid":server_pid,"start_ticks":start_ticks,"boot_id":boot,
                    "original_server_observed_stopped":true,"kernel_socket_absent":true,
                    "socket_path":socket_path,"socket_absent":!stale_socket,
                    "stale_filesystem_socket_retained":stale_socket,
                    "cleanup_command_succeeded":cleanup.is_ok(),"setup_replayed":false,
                }))?)?;
                return Ok(());
            }
            ensure!(state.trim() != "remote-boot-changed", "remote boot changed during owned cleanup; original outcome is not rewritten");
            ensure!(matches!(state.trim(), "original-server-alive" | "kernel-socket-still-present"),
                "invalid cleanup observation: {state:?}");
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

#[tokio::test]
async fn real_remote_tmux_reopen_preserves_identity_and_refuses_foreground_restart() -> Result<()> {
    let evidence_root = std::env::var_os("SHENKO_TMUX_EVIDENCE_ROOT");
    let target = match std::env::var("SHENKO_TMUX_SSH_TARGET") {
        Ok(target) => target,
        Err(std::env::VarError::NotPresent) => {
            ensure!(evidence_root.is_none(), "SHENKO_TMUX_EVIDENCE_ROOT requires the provisioned SSH target; refusing to skip");
            eprintln!("SKIP: set SHENKO_TMUX_SSH_TARGET, SHENKO_TMUX_SSH_KNOWN_HOSTS, SHENKO_TMUX_SSH_KEY");
            return Ok(());
        }
        Err(error) => return Err(error.into()),
    };
    let (user, host_port) = target.split_once('@').context("target needs user@host:port")?;
    let (host, port) = host_port.rsplit_once(':').context("target needs explicit port")?;
    let target = SshTarget {
        user: user.into(), host: host.into(), port: port.parse()?,
        known_hosts_path: Some(PathBuf::from(std::env::var("SHENKO_TMUX_SSH_KNOWN_HOSTS")?)),
        key_path: Some(PathBuf::from(std::env::var("SHENKO_TMUX_SSH_KEY")?)),
        password: None, use_agent: false,
    };
    let id = EntityId::new();
    let socket_path = format!("/tmp/shenko-tmux-reopen-{id}.sock");
    let socket = TmuxSocket::Path { path: socket_path.clone() };
    // All shell fragments are fixed or generated UUIDs, never user text.
    let tmux = format!("tmux -S '{socket_path}'");
    let executor = SshExecutor::over_ssh(target.clone());
    let evidence_root = match evidence_root {
        Some(path) => {
            ensure!(!path.is_empty(), "SHENKO_TMUX_EVIDENCE_ROOT must not be empty");
            PathBuf::from(path)
        }
        None => std::env::temp_dir(),
    };
    let root = evidence_root.join(format!("shenko-real-tmux-reopen-{id}"));
    std::fs::create_dir_all(&root)?;
    let command_seconds = budget("SHENKO_TMUX_SSH_COMMAND_TIMEOUT_SECS", 120, 300)?;
    let fixture_seconds = budget("SHENKO_TMUX_FIXTURE_TIMEOUT_SECS", 900, 3600)?;
    ensure!(fixture_seconds >= command_seconds, "fixture budget is shorter than one command budget");
    // Location and credential-selection paths only; never credential bytes,
    // passwords or tokens, even if SshTarget later gains additional fields.
    let target_observation = serde_json::json!({
        "host":target.host,"port":target.port,"user":target.user,
        "known_hosts_path":target.known_hosts_path,"key_path":target.key_path,
        "use_agent":target.use_agent,
    });
    std::fs::write(root.join("fixture.json"), serde_json::to_vec_pretty(&serde_json::json!({
        "target":target_observation,"socket_path":socket_path,"command_timeout_seconds":command_seconds,
        "fixture_timeout_seconds":fixture_seconds,"local_store_directory":root,
        "basis":"15s setup timed out while the original remote command later created its server; slow-host local Store-only validation took 87.79s",
    }))?)?;
    let fixture = RemoteFixture { executor, root: root.clone(), command_seconds };
    eprintln!("remote tmux reopen evidence: {} ; owned socket: {socket_path}", root.display());
    eprintln!("remote command budget: {command_seconds}s ; fixture budget: {fixture_seconds}s");
    let result = tokio::time::timeout(Duration::from_secs(fixture_seconds), async {
        let pane = fixture.remote("setup", &format!(
            "{tmux} -f /dev/null new-session -d -s identity -c /tmp -P -F '#{{pane_id}}' 'exec bash --noprofile --norc -i'"
        )).await?.trim().to_string();
        ensure!(pane.strip_prefix('%').is_some_and(|id|
            !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit())), "invalid owned pane id");
        let probe = TmuxSeat::remote_socket(target.clone(), socket.clone())?;
        let mut shell_pid = None;
        for _ in 0..30 {
            let current = probe.resolve_pane(&pane).await?;
            if current.current_command == "bash" {
                shell_pid = Some(current.pane_pid);
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let shell_pid = shell_pid.context("owned interactive shell never became ready")?;
        fixture.remote("start-original-foreground", &format!("set -e\n{tmux} send-keys -l -t '{pane}' 'cat'\n{tmux} send-keys -t '{pane}' Enter")).await?;
        let mut ready = false;
        for _ in 0..30 {
            if probe.resolve_pane(&pane).await?.current_command == "cat" {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ensure!(ready, "owned cat pane never became ready");
        let database = root.join("store.db");
        let cas = root.join("cas");
        let store = Arc::new(Store::open(database.clone(), cas.clone())?);
        let task = EntityId::new();
        let input = store.cas.seal_object(b"real remote tmux reopen", "text/plain", "fixture", "raw", 1)?.object;
        let mut batch = WriteBatch::new();
        batch.task_upserts.push(TaskRecord::subject_root(task, EntityId::new(), input,
            CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO)));
        store.commit(batch)?;
        let runtime = SeatRuntime::new(Arc::clone(&store));
        let receipt = runtime.attach_existing_tmux(TmuxAttachRequest {
            task_id: task, seat_id: Some(EntityId::new()), supersedes_seat_id: None,
            lease_id: EntityId::new(), lease_epoch: 1,
            fence_capability: format!("tmux.send-keys:{pane}"), target: pane.clone(),
            socket: socket.clone(), ssh_target: Some(target.clone()),
        }).await?;
        let SeatLocation::Tmux { remote_identity: Some(original), .. } = &receipt.location else {
            anyhow::bail!("attach did not preserve the original remote identity");
        };
        ensure!(original.process.socket_path == socket_path, "different tmux socket recorded");
        ensure!(original.process.pane_pid == shell_pid, "fixture replaced its persistent shell");
        let foreground = original.foreground.as_ref().context("foreground identity missing")?;
        ensure!(foreground.pid != shell_pid, "fixture did not create a distinct foreground job");
        let original_seat = serde_json::to_value(store.seat(receipt.seat_id)?.unwrap())?;
        let original_lease = serde_json::to_value(store.seat_lease(receipt.lease_id)?.unwrap())?;
        runtime.close().await?;
        drop(runtime);
        drop(store);

        let store = Arc::new(Store::open(database, cas)?);
        let runtime = SeatRuntime::new(Arc::clone(&store));
        let handle = runtime.reattach_remote_tmux(receipt.seat_id, target.clone(), socket.clone()).await?;
        ensure!(handle.process_identity == receipt.handle.process_identity, "reopen changed process identity");
        ensure!(serde_json::to_value(store.seat(receipt.seat_id)?.unwrap())? == original_seat,
            "reopen rewrote the original seat");
        ensure!(serde_json::to_value(store.seat_lease(receipt.lease_id)?.unwrap())? == original_lease,
            "reopen changed the original lease");
        let observation = runtime.observe(&pane).await?;
        ensure!(observation.seat.process_identity == receipt.handle.process_identity,
            "observation discarded the original identity");
        let before_replacement = serde_json::to_value(store.seat(receipt.seat_id)?.unwrap())?;
        // End only the foreground job, preserving the shell, pane, server,
        // cwd and command name of the next job. A pane-root token alone would
        // silently adopt that new process as the original attached agent.
        fixture.remote("stop-original-foreground", &format!("{tmux} send-keys -t '{pane}' C-c")).await?;
        let mut shell_returned = false;
        for _ in 0..30 {
            let current = probe.resolve_pane(&pane).await?;
            ensure!(current.pane_pid == shell_pid, "foreground exit killed the pane shell");
            if current.current_command == "bash" {
                shell_returned = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ensure!(shell_returned, "owned foreground job did not exit");
        fixture.remote("start-replacement-foreground", &format!("set -e\n{tmux} send-keys -l -t '{pane}' 'cat'\n{tmux} send-keys -t '{pane}' Enter")).await?;
        let mut replacement = false;
        for _ in 0..30 {
            let current = probe.resolve_pane(&pane).await?;
            ensure!(current.pane_pid == shell_pid, "restarted foreground job replaced its shell");
            if current.current_command == "cat" {
                ensure!(current.cwd == "/tmp", "foreground replacement changed cwd");
                replacement = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        ensure!(replacement, "same-command replacement never became ready");
        ensure!(runtime.observe(&pane).await.is_err(), "old live handle adopted the replacement");
        runtime.close().await?;
        let restarted = SeatRuntime::new(Arc::clone(&store));
        let error = restarted.reattach_remote_tmux(receipt.seat_id, target.clone(), socket.clone()).await.unwrap_err();
        ensure!(format!("{error:#}").contains("changed since binding"), "unexpected refusal: {error:#}");
        ensure!(serde_json::to_value(store.seat(receipt.seat_id)?.unwrap())? == before_replacement,
            "failed reopen rewrote original history");
        ensure!(serde_json::to_value(store.seat_lease(receipt.lease_id)?.unwrap())? == original_lease,
            "failed reopen changed original writer lease");
        let (fleet, _) = restarted.fleet_view(Some(task)).await?;
        ensure!(fleet.len() == 1 && fleet[0].durable_only, "replacement became a live seat");
        restarted.close().await?;
        Ok::<_, anyhow::Error>(())
    }).await.map_err(|error| anyhow::anyhow!("remote tmux reopen fixture timed out: {error}"))
        .and_then(|result| result);
    let scenario_saved = std::fs::write(root.join("scenario.json"), serde_json::to_vec_pretty(&serde_json::json!({
        "passed":result.is_ok(),"error":result.as_ref().err().map(|error| format!("{error:#}")),
    }))?);
    let cleanup = fixture.cleanup(&tmux, &socket_path).await;
    if let Err(error) = &cleanup { eprintln!("owned fixture cleanup failed: {error:#}"); }
    let summary_path = root.join("summary.json");
    let summary_saved = std::fs::write(&summary_path, serde_json::to_vec_pretty(&serde_json::json!({
        "schema_version":1,"fixture":"real_remote_tmux_reopen_preserves_identity_and_refuses_foreground_restart",
        "fixture_id":id,"evidence_directory":root,"owned_socket":socket_path,"target":target_observation,
        "passed":result.is_ok() && scenario_saved.is_ok() && cleanup.is_ok(),
        "scenario_succeeded":result.is_ok(),"cleanup_succeeded":cleanup.is_ok(),
        "scenario_error":result.as_ref().err().map(|error| format!("{error:#}")),
        "cleanup_error":cleanup.as_ref().err().map(|error| format!("{error:#}")),
        "scenario_record":"scenario.json","cleanup_record":"cleanup.json",
        "command_records":"*.request.json and *.result.json retain original execution ids/outcomes",
        "setup_replayed":false,"evidence_retained_on_success":true,
    }))?);
    eprintln!("retained remote tmux fixture summary: {} ; scenario={} cleanup={}",
        summary_path.display(), result.is_ok(), cleanup.is_ok());
    result?;
    scenario_saved?;
    cleanup?;
    summary_saved?;
    Ok(())
}
