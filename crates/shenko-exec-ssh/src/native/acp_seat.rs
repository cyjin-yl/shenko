//! Native `seat.acp:1` handler — pure Agent Client Protocol (ACP v2 primary,
//! graceful v1 negotiation) persistent-dialogue control surface on the shared
//! [`SeatRuntime`].
//!
//! Cohesive operations under one compact handler:
//! `op: "open" | "resume" | "prompt" | "list_sessions" | "cancel" | "close"`.
//! Pairs with `seat.observe:1`, `seat.respond:1`, and `seat.fleet:1`.
//! Zero vendor allowlists; any explicit ACP-speaking command argv works.

use super::support;
use crate::seat::{
    SeatAdapter as _,
    acp::{ACP_ADAPTER_VERSION, AcpSeat},
    runtime::{SeatAttachment, SeatRuntime},
};
use anyhow::{Context as _, Result, bail, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_kernel::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_store::{SeatLeaseRequest, SeatLocation, Store};
use shenko_types::{
    ids::EntityId,
    object::Digest,
    operation::{EffectStatus, OperationOutcome, OperationRecord},
    task::{ImplementationRef, TaskRecord},
};
use std::{path::PathBuf, sync::Arc};

const ACP_SEAT_CONTRACT: &[u8] = b"shenko.seat.acp/v1: pure Agent Client Protocol (ACP v2 primary, v1 negotiated fallback) persistent-dialogue operations (open, resume, prompt, list_sessions, cancel, close) over an owned stdio child bound to a durable SeatLocation::Acp record and v2 writer lease; unknown transport outcomes stay unknown and reconcile is query-only";

// Fixed plugin UUID for `seat.acp:1` (parsed statically without expect/unwrap).
const ACP_SEAT_PLUGIN_BYTES: [u8; 16] = [
    0x4e, 0x91, 0x7c, 0x2a, 0x6f, 0x3b, 0x4d, 0x85, 0xa2, 0x1e, 0x5c, 0x8f, 0x90, 0x41, 0x2b, 0x7d,
];

fn acp_plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_bytes(ACP_SEAT_PLUGIN_BYTES))
}

/// Installed `seat.acp:1` authority — persistent ACP v2 coding seat lifecycle
/// and turn dialogue over [`SeatRuntime`].
pub struct SeatAcpHandler {
    store: Arc<Store>,
    runtime: Arc<SeatRuntime>,
}

impl SeatAcpHandler {
    pub fn new(store: Arc<Store>, runtime: Arc<SeatRuntime>) -> Self {
        Self { store, runtime }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum AcpSeatOp {
    Open {
        command: Vec<String>,
        cwd: String,
        #[serde(default)]
        mcp_servers: Vec<Value>,
        #[serde(default)]
        seat_id: Option<EntityId>,
        #[serde(default)]
        supersedes_seat_id: Option<EntityId>,
        lease_id: EntityId,
        lease_epoch: u64,
        fence_capability: String,
    },
    Resume {
        #[serde(default)]
        location_id: Option<String>,
        #[serde(default)]
        command: Option<Vec<String>>,
        cwd: String,
        session_id: String,
        #[serde(default)]
        mcp_servers: Vec<Value>,
        #[serde(default)]
        seat_id: Option<EntityId>,
        #[serde(default)]
        supersedes_seat_id: Option<EntityId>,
        #[serde(default)]
        lease_id: Option<EntityId>,
        #[serde(default)]
        lease_epoch: Option<u64>,
        #[serde(default)]
        fence_capability: Option<String>,
    },
    Prompt {
        location_id: String,
        text: String,
        #[serde(default)]
        idempotency_key: Option<String>,
    },
    ListSessions {
        location_id: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default)]
        cursor: Option<String>,
    },
    Cancel {
        location_id: String,
    },
    Close {
        location_id: String,
        #[serde(default)]
        retire: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpSeatFrozen {
    schema_version: u32,
    request: AcpSeatOp,
}

fn validate_command(command: &[String]) -> Result<()> {
    ensure!(
        !command.is_empty() && command.iter().all(|a| !a.is_empty() && !a.contains('\0')),
        "seat.acp command must be non-empty argv without NUL bytes"
    );
    ensure!(
        command.iter().map(String::len).sum::<usize>() <= 64 * 1024,
        "seat.acp command exceeds 64KiB"
    );
    Ok(())
}

fn validate_path(field: &str, value: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= 4096 && !value.contains('\0'),
        "seat.acp {field} must be non-empty, <= 4KiB, without NUL"
    );
    Ok(())
}

fn validate_new_binding(
    seat_id: Option<EntityId>,
    supersedes_seat_id: Option<EntityId>,
    lease_epoch: u64,
    fence_capability: &str,
) -> Result<()> {
    ensure!(
        seat_id.is_some() != supersedes_seat_id.is_some(),
        "seat.acp requires exactly one of seat_id (new) or supersedes_seat_id (relocate)"
    );
    ensure!(lease_epoch > 0, "seat.acp lease_epoch must be > 0");
    ensure!(
        !fence_capability.is_empty() && fence_capability.len() <= 256,
        "seat.acp fence_capability must be non-empty and <= 256 bytes"
    );
    Ok(())
}

fn validate_op(op: &AcpSeatOp) -> Result<()> {
    match op {
        AcpSeatOp::Open {
            command,
            cwd,
            seat_id,
            supersedes_seat_id,
            lease_epoch,
            fence_capability,
            ..
        } => {
            validate_command(command)?;
            validate_path("cwd", cwd)?;
            validate_new_binding(*seat_id, *supersedes_seat_id, *lease_epoch, fence_capability)?;
        }
        AcpSeatOp::Resume {
            location_id,
            command,
            cwd,
            session_id,
            seat_id,
            supersedes_seat_id,
            lease_id,
            lease_epoch,
            fence_capability,
            ..
        } => {
            validate_path("cwd", cwd)?;
            ensure!(
                !session_id.is_empty() && session_id.len() <= 512 && !session_id.contains('\0'),
                "seat.acp resume session_id must be non-empty, <= 512 bytes, without NUL"
            );
            match (location_id, command) {
                (Some(loc), None) => {
                    ensure!(!loc.is_empty(), "seat.acp resume location_id must be non-empty");
                }
                (None, Some(cmd)) => {
                    validate_command(cmd)?;
                    ensure!(lease_id.is_some(), "seat.acp resume spawn requires lease_id");
                    let epoch = lease_epoch.context("seat.acp resume spawn requires lease_epoch")?;
                    let cap = fence_capability
                        .as_deref()
                        .context("seat.acp resume spawn requires fence_capability")?;
                    validate_new_binding(*seat_id, *supersedes_seat_id, epoch, cap)?;
                }
                _ => bail!("seat.acp resume requires exactly one of location_id or command"),
            }
        }
        AcpSeatOp::Prompt {
            location_id,
            text,
            idempotency_key,
        } => {
            ensure!(!location_id.is_empty(), "seat.acp prompt location_id must be non-empty");
            ensure!(
                !text.is_empty() && text.len() <= 256 * 1024 && !text.contains('\0'),
                "seat.acp prompt text must be non-empty, <= 256KiB, without NUL"
            );
            if let Some(key) = idempotency_key {
                ensure!(
                    !key.is_empty() && key.len() <= 256 && !key.contains('\0'),
                    "seat.acp idempotency_key must be non-empty, <= 256 bytes, without NUL"
                );
            }
        }
        AcpSeatOp::ListSessions { location_id, cwd, .. } => {
            ensure!(!location_id.is_empty(), "seat.acp list_sessions location_id must be non-empty");
            if let Some(dir) = cwd {
                validate_path("cwd", dir)?;
            }
        }
        AcpSeatOp::Cancel { location_id } | AcpSeatOp::Close { location_id, .. } => {
            ensure!(!location_id.is_empty(), "seat.acp location_id must be non-empty");
        }
    }
    Ok(())
}

struct AcpBindRequest {
    task_id: EntityId,
    seat_id: Option<EntityId>,
    supersedes_seat_id: Option<EntityId>,
    lease_id: EntityId,
    lease_epoch: u64,
    fence_capability: String,
    remote_session_id: String,
}

async fn bind_acp_seat(
    store: &Store,
    runtime: &SeatRuntime,
    seat: Arc<AcpSeat>,
    req: AcpBindRequest,
) -> Result<(EntityId, crate::seat::SeatHandle)> {
    let location = SeatLocation::Acp {
        host: "local".into(),
        remote_session_id: req.remote_session_id,
    };
    let seat_record_id = match (req.seat_id, req.supersedes_seat_id) {
        (Some(id), None) => {
            store.register_seat(
                id,
                req.task_id,
                seat.adapter_id().as_str(),
                ACP_ADAPTER_VERSION,
                location,
            )?;
            id
        }
        (None, Some(prev)) => {
            let rec = store.relocate_seat(
                prev,
                req.task_id,
                seat.adapter_id().as_str(),
                ACP_ADAPTER_VERSION,
                location,
            )?;
            rec.seat_id
        }
        _ => bail!("exactly one of seat_id or supersedes_seat_id is required"),
    };
    store.acquire_seat_lease(SeatLeaseRequest {
        lease_id: req.lease_id,
        seat_id: seat_record_id,
        holder_task_id: req.task_id,
        lease_epoch: req.lease_epoch,
        fence_capability: req.fence_capability,
    })?;
    let handle = runtime
        .attach(
            seat,
            SeatAttachment {
                task_id: req.task_id,
                seat_record_id,
                lease_id: req.lease_id,
            },
        )
        .await?;
    Ok((seat_record_id, handle))
}

#[async_trait]
impl NativeTaskHandler for SeatAcpHandler {
    fn purpose(&self) -> Option<&'static str> { Some("外部 coding agent 会话") }
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "seat.acp".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: acp_plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-seat-acp/1".into(),
            authority_refs: vec!["seat.acp.session/v1".into()],
            prompt_section: Some(
                "seat.acp/v1 提供纯 ACP（优先 v2、兼容 v1 协商）长连接会话控制接口。通过 [delegate:seat.acp:1] 传入 {\"op\":\"open\"|\"resume\"|\"prompt\"|\"list_sessions\"|\"cancel\"|\"close\", ...}：open 需 command/cwd/seat_id(或 supersedes_seat_id)/lease_id/lease_epoch/fence_capability 及可选 mcp_servers；prompt 需 location_id/text 及可选 idempotency_key；resume 支持在现有 location_id 或新进程上续接 session_id；list_sessions/cancel/close 按 location_id 操作。与 seat.observe:1、seat.respond:1、seat.fleet:1 共享同一 SeatRuntime 与 v2 写者租约。unknown 表示传输/确认不确定，reconcile 只读原回执。"
                    .into(),
            ),
        })
    }

    async fn execute(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        support::verify_wiring(
            &self.store,
            &invocation,
            "seat.acp",
            1,
            acp_plugin_id(),
        )?;
        let task_id = invocation.task.task_id;
        let op: AcpSeatOp = serde_json::from_value(std::mem::take(&mut invocation.input))?;
        validate_op(&op)?;
        let frozen = AcpSeatFrozen {
            schema_version: 1,
            request: op,
        };
        let op_name = match &frozen.request {
            AcpSeatOp::Open { .. } => "open",
            AcpSeatOp::Resume { .. } => "resume",
            AcpSeatOp::Prompt { .. } => "prompt",
            AcpSeatOp::ListSessions { .. } => "list_sessions",
            AcpSeatOp::Cancel { .. } => "cancel",
            AcpSeatOp::Close { .. } => "close",
        };
        let input_ref = support::seal(&self.store, &frozen, "seat-acp-frozen-input")?;
        let (mut operation, mut attempt) = support::operation_parts(
            &self.store,
            &invocation,
            acp_plugin_id(),
            Digest::blake3(ACP_SEAT_CONTRACT),
            "seat.acp.v1",
            input_ref,
            json!({
                "provider": "seat.acp.v2",
                "op": op_name,
            }),
            "one pure ACP protocol operation against a managed stdio coding seat; transport uncertainty stays unknown",
            "read durable seat/operation facts; reconcile never re-spawns or re-sends an ACP prompt",
        )?;
        if let Some(existing) = self
            .store
            .arm_external_operation(&invocation.task_invocation, &mut operation, &mut attempt)?
        {
            return Ok(existing);
        }

        let (payload, outcome, effect) = self.run_op(&frozen.request, task_id).await;
        support::observe_record(
            &self.store,
            &operation,
            &attempt,
            "seat.acp.v1",
            &payload,
            outcome,
            effect,
        )
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        support::reconcile_query_only(
            &self.store,
            task,
            operation_id,
            "seat.acp",
            1,
            acp_plugin_id(),
            "seat.acp.v1",
            Digest::blake3(ACP_SEAT_CONTRACT),
            "seat-acp-recovery",
            "controller recovered; durable seat and operation facts remain authority and reconcile never re-executes ACP calls",
        )
    }
}

impl SeatAcpHandler {
    async fn run_op(
        &self,
        op: &AcpSeatOp,
        task_id: EntityId,
    ) -> (Value, Option<OperationOutcome>, EffectStatus) {
        match op {
            AcpSeatOp::Open {
                command,
                cwd,
                mcp_servers,
                seat_id,
                supersedes_seat_id,
                lease_id,
                lease_epoch,
                fence_capability,
            } => {
                let opened: Result<Value> = async {
                    let seat = Arc::new(
                        AcpSeat::spawn_initialized(command.clone(), Some(PathBuf::from(cwd))).await?,
                    );
                    let session_res = seat.new_session(cwd, mcp_servers.clone()).await;
                    let session_id = match session_res {
                        Ok(sid) => sid,
                        Err(err) => {
                            return match seat.close().await {
                                Ok(_) => Err(err),
                                Err(close_err) => Err(err.context(format!(
                                    "ACP teardown after session/new failure also failed: {close_err:#}"
                                ))),
                            };
                        }
                    };
                    let bound = bind_acp_seat(
                        &self.store,
                        &self.runtime,
                        Arc::clone(&seat),
                        AcpBindRequest {
                            task_id,
                            seat_id: *seat_id,
                            supersedes_seat_id: *supersedes_seat_id,
                            lease_id: *lease_id,
                            lease_epoch: *lease_epoch,
                            fence_capability: fence_capability.clone(),
                            remote_session_id: session_id.clone(),
                        },
                    )
                    .await;
                    match bound {
                        Ok((seat_record_id, handle)) => {
                            let lifecycle = seat.session_lifecycle().await;
                            Ok(json!({
                                "schema_version": 1,
                                "op": "open",
                                "status": "attached",
                                "seat_id": seat_record_id,
                                "lease_id": lease_id,
                                "location_id": handle.location_id,
                                "remote_session_id": handle.remote_session_id,
                                "adapter": handle.adapter.as_str(),
                                "adapter_version": handle.adapter_version,
                                "control_mode": handle.adapter.control_mode().as_str(),
                                "sdk_owned": handle.adapter.control_mode().is_sdk_owned(),
                                "lifecycle": lifecycle,
                            }))
                        }
                        Err(err) => match seat.close().await {
                            Ok(_) => Err(err),
                            Err(close_err) => Err(err.context(format!(
                                "ACP teardown after durable bind failure also failed: {close_err:#}"
                            ))),
                        },
                    }
                }
                .await;
                match opened {
                    Ok(payload) => (payload, Some(OperationOutcome::Succeeded), EffectStatus::Complete),
                    Err(err) => (
                        json!({
                            "schema_version": 1,
                            "op": "open",
                            "status": "refused",
                            "error": format!("{err:#}"),
                        }),
                        Some(OperationOutcome::Failed),
                        EffectStatus::None,
                    ),
                }
            }
            AcpSeatOp::Resume {
                location_id,
                command,
                cwd,
                session_id,
                mcp_servers,
                seat_id,
                supersedes_seat_id,
                lease_id,
                lease_epoch,
                fence_capability,
            } => {
                let resumed: Result<Value> = async {
                    if let Some(loc) = location_id {
                        let (seat, attachment) = self.runtime.acp_seat(loc).await?;
                        self.store
                            .check_seat_write(attachment.lease_id, attachment.task_id)
                            .context("seat.acp resume writer lease check failed")?;
                        let raw = seat
                            .resume_session(session_id, cwd, mcp_servers.clone())
                            .await?;
                        let lifecycle = seat.session_lifecycle().await;
                        Ok(json!({
                            "schema_version": 1,
                            "op": "resume",
                            "status": "resumed",
                            "seat_id": attachment.seat_record_id,
                            "lease_id": attachment.lease_id,
                            "location_id": loc,
                            "remote_session_id": session_id,
                            "lifecycle": lifecycle,
                            "result": raw,
                        }))
                    } else if let Some(cmd) = command {
                        let lease_id = lease_id.context("missing lease_id")?;
                        let lease_epoch = lease_epoch.context("missing lease_epoch")?;
                        let fence_capability = fence_capability
                            .clone()
                            .context("missing fence_capability")?;
                        let seat = Arc::new(
                            AcpSeat::spawn_initialized(cmd.clone(), Some(PathBuf::from(cwd)))
                                .await?,
                        );
                        let raw = match seat
                            .resume_session(session_id, cwd, mcp_servers.clone())
                            .await
                        {
                            Ok(val) => val,
                            Err(err) => {
                                return match seat.close().await {
                                    Ok(_) => Err(err),
                                    Err(close_err) => Err(err.context(format!(
                                        "ACP teardown after session/resume failure also failed: {close_err:#}"
                                    ))),
                                };
                            }
                        };
                        match bind_acp_seat(
                            &self.store,
                            &self.runtime,
                            Arc::clone(&seat),
                            AcpBindRequest {
                                task_id,
                                seat_id: *seat_id,
                                supersedes_seat_id: *supersedes_seat_id,
                                lease_id,
                                lease_epoch,
                                fence_capability,
                                remote_session_id: session_id.clone(),
                            },
                        )
                        .await
                        {
                            Ok((seat_record_id, handle)) => {
                                let lifecycle = seat.session_lifecycle().await;
                                Ok(json!({
                                    "schema_version": 1,
                                    "op": "resume",
                                    "status": "attached",
                                    "seat_id": seat_record_id,
                                    "lease_id": lease_id,
                                    "location_id": handle.location_id,
                                    "remote_session_id": handle.remote_session_id,
                                    "adapter": handle.adapter.as_str(),
                                    "adapter_version": handle.adapter_version,
                                    "control_mode": handle.adapter.control_mode().as_str(),
                                    "sdk_owned": handle.adapter.control_mode().is_sdk_owned(),
                                    "lifecycle": lifecycle,
                                    "result": raw,
                                }))
                            }
                            Err(err) => match seat.close().await {
                                Ok(_) => Err(err),
                                Err(close_err) => Err(err.context(format!(
                                    "ACP teardown after resume bind failure also failed: {close_err:#}"
                                ))),
                            },
                        }
                    } else {
                        bail!("seat.acp resume requires location_id or command");
                    }
                }
                .await;
                match resumed {
                    Ok(payload) => (payload, Some(OperationOutcome::Succeeded), EffectStatus::Complete),
                    Err(err) => (
                        json!({
                            "schema_version": 1,
                            "op": "resume",
                            "status": "refused",
                            "error": format!("{err:#}"),
                        }),
                        Some(OperationOutcome::Failed),
                        EffectStatus::None,
                    ),
                }
            }
            AcpSeatOp::Prompt {
                location_id,
                text,
                idempotency_key,
            } => {
                let res: Result<(Value, Option<OperationOutcome>, EffectStatus)> = async {
                    let (seat, attachment) = self.runtime.acp_seat(location_id).await?;
                    self.store
                        .check_seat_write(attachment.lease_id, attachment.task_id)
                        .context("seat.acp prompt writer lease check failed")?;
                    let prompt_outcome = seat.prompt(text, idempotency_key.as_deref()).await?;
                    let lifecycle = seat.session_lifecycle().await;
                    let is_unknown = prompt_outcome.status == "unknown";
                    let payload = json!({
                        "schema_version": 1,
                        "op": "prompt",
                        "seat_id": attachment.seat_record_id,
                        "lease_id": attachment.lease_id,
                        "location_id": location_id,
                        "prompt_outcome": prompt_outcome,
                        "lifecycle": lifecycle,
                    });
                    if is_unknown {
                        Ok((payload, None, EffectStatus::Unknown))
                    } else {
                        Ok((payload, Some(OperationOutcome::Succeeded), EffectStatus::Complete))
                    }
                }
                .await;
                match res {
                    Ok(tuple) => tuple,
                    Err(err) => (
                        json!({
                            "schema_version": 1,
                            "op": "prompt",
                            "status": "refused",
                            "location_id": location_id,
                            "error": format!("{err:#}"),
                        }),
                        Some(OperationOutcome::Failed),
                        EffectStatus::None,
                    ),
                }
            }
            AcpSeatOp::ListSessions {
                location_id,
                cwd,
                cursor,
            } => {
                let res: Result<Value> = async {
                    let (seat, attachment) = self.runtime.acp_seat(location_id).await?;
                    let list = seat
                        .list_sessions(cwd.as_deref(), cursor.as_deref())
                        .await?;
                    Ok(json!({
                        "schema_version": 1,
                        "op": "list_sessions",
                        "status": "ok",
                        "seat_id": attachment.seat_record_id,
                        "location_id": location_id,
                        "result": list,
                    }))
                }
                .await;
                match res {
                    Ok(payload) => (payload, Some(OperationOutcome::Succeeded), EffectStatus::Complete),
                    Err(err) => (
                        json!({
                            "schema_version": 1,
                            "op": "list_sessions",
                            "status": "refused",
                            "location_id": location_id,
                            "error": format!("{err:#}"),
                        }),
                        Some(OperationOutcome::Failed),
                        EffectStatus::None,
                    ),
                }
            }
            AcpSeatOp::Cancel { location_id } => {
                let res: Result<Value> = async {
                    let (seat, attachment) = self.runtime.acp_seat(location_id).await?;
                    let response = self.runtime.interrupt(location_id).await?;
                    let lifecycle = seat.session_lifecycle().await;
                    Ok(json!({
                        "schema_version": 1,
                        "op": "cancel",
                        "status": "sent",
                        "seat_id": attachment.seat_record_id,
                        "location_id": location_id,
                        "response": response,
                        "lifecycle": lifecycle,
                    }))
                }
                .await;
                match res {
                    Ok(payload) => (payload, Some(OperationOutcome::Succeeded), EffectStatus::Complete),
                    Err(err) => (
                        json!({
                            "schema_version": 1,
                            "op": "cancel",
                            "status": "refused",
                            "location_id": location_id,
                            "error": format!("{err:#}"),
                        }),
                        Some(OperationOutcome::Failed),
                        EffectStatus::None,
                    ),
                }
            }
            AcpSeatOp::Close { location_id, retire } => {
                let res: Result<Value> = async {
                    let (_seat, attachment) = self.runtime.acp_seat(location_id).await?;
                    self.store
                        .check_seat_write(attachment.lease_id, attachment.task_id)
                        .context("seat.acp close writer lease check failed")?;
                    self.runtime.detach(location_id).await?;
                    let retired = if *retire {
                        Some(self.store.retire_seat(attachment.seat_record_id)?)
                    } else {
                        None
                    };
                    Ok(json!({
                        "schema_version": 1,
                        "op": "close",
                        "status": "closed",
                        "seat_id": attachment.seat_record_id,
                        "location_id": location_id,
                        "retired": retired.is_some(),
                    }))
                }
                .await;
                match res {
                    Ok(payload) => (payload, Some(OperationOutcome::Succeeded), EffectStatus::Complete),
                    Err(err) => (
                        json!({
                            "schema_version": 1,
                            "op": "close",
                            "status": "refused",
                            "location_id": location_id,
                            "error": format!("{err:#}"),
                        }),
                        Some(OperationOutcome::Failed),
                        EffectStatus::None,
                    ),
                }
            }
        }
    }
}
