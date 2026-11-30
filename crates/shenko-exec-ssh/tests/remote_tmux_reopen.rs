//! Real OpenSSH + Linux /proc + a newly owned tmux socket. Opt in with:
//! SHENKO_TMUX_SSH_TARGET=user@host:port
//! SHENKO_TMUX_SSH_KNOWN_HOSTS=/absolute/public-known-hosts
//! SHENKO_TMUX_SSH_KEY=/absolute/authorized-private-key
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
use std::{path::PathBuf, sync::Arc, time::Duration};

async fn remote(executor: &SshExecutor, command: &str) -> Result<String> {
    let result = executor.run_with_timeout(command, 15).await?;
    ensure!(result.success(), "owned SSH fixture command failed: {result:?}");
    Ok(result.stdout)
}

#[tokio::test]
async fn real_remote_tmux_reopen_preserves_identity_and_refuses_foreground_restart() -> Result<()> {
    let Ok(target) = std::env::var("SHENKO_TMUX_SSH_TARGET") else {
        eprintln!("SKIP: set SHENKO_TMUX_SSH_TARGET, SHENKO_TMUX_SSH_KNOWN_HOSTS, SHENKO_TMUX_SSH_KEY");
        return Ok(());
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
    let root = std::env::temp_dir().join(format!("shenko-real-tmux-reopen-{id}"));
    std::fs::create_dir_all(&root)?;
    eprintln!("remote tmux reopen evidence: {} ; owned socket: {socket_path}", root.display());
    let result = tokio::time::timeout(Duration::from_secs(120), async {
        let pane = remote(&executor, &format!(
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
        remote(&executor, &format!("set -e\n{tmux} send-keys -l -t '{pane}' 'cat'\n{tmux} send-keys -t '{pane}' Enter")).await?;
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
        remote(&executor, &format!("{tmux} send-keys -t '{pane}' C-c")).await?;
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
        remote(&executor, &format!("set -e\n{tmux} send-keys -l -t '{pane}' 'cat'\n{tmux} send-keys -t '{pane}' Enter")).await?;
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
    let cleanup = remote(&executor, &format!("{tmux} kill-server")).await;
    if let Err(error) = &cleanup { eprintln!("owned fixture cleanup failed: {error:#}"); }
    result?;
    cleanup?;
    std::fs::remove_dir_all(root)?;
    Ok(())
}
