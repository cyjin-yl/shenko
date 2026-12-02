//! The live seat registry — the only path between durable seat records and
//! live adapters.
//!
//! Every observation flows through here so that question persistence is not
//! optional: a question a model could answer is durably recorded *before*
//! any answer path can see it, bound to the lease, seat incarnation and task
//! revision that observed it.
//!
//! Every answer flows through here in the order
//!
//! 1. **commit the decision** — a compare-and-swap on the question revision,
//!    the seat incarnation, the task revision and the writer epoch the
//!    decider actually read. The question moves to `decision_committed`, so a
//!    second decision for the same question is refused and a crash leaves a
//!    durable decision instead of nothing.
//! 2. **plan the effect** — the exact bytes that will be written, with their
//!    digest. Nothing is sent yet.
//! 3. **preflight** — the adapter re-reads the *live* protocol or screen
//!    state. A question that is gone, a program that changed or a pane that
//!    was reused refuses the write.
//! 4. **arm** — the digest and the carrying operation are recorded, and the
//!    question moves to `responding`. From here the effect may have reached
//!    the remote side, so recovery never re-sends it.
//! 5. **execute** — the transport runs outside any database transaction.
//! 6. **record the evidence** — a confirmed answer ends `answered`, an
//!    unconfirmed one ends `answer_unknown`, a refusal before the write ends
//!    `not_sent` and a remote rejection ends `withdrawn`.
//!
//! The decision's authority snapshot travels with the effect
//! ([`SeatWriteFence`]). Claim and arm compare the durable bindings, but the
//! transport does not yet hold an exclusion against concurrent Store
//! revocation through the actual write. Carrying an epoch alone is not that
//! continuous fence.
//!
//! After a process restart, [`SeatRuntime::reattach_active_seats`] rebuilds
//! this registry from the durable records (R070): transports that outlive
//! the process (a local tmux pane) are re-discovered under the recorded
//! writer lease, and `durable_questions` is re-seeded by recomputing each
//! stored question's semantic id. Managed processes and PTYs die with the
//! process that spawned them; their records stay durable-only. [`observe`]
//! additionally adopts a still-open stored question by fingerprint match,
//! so re-observing one never writes a duplicate record.

use crate::seat::{
    AnswerConfirmation, PreflightRefusalKind, QuestionSourceKind, SeatAdapter, SeatAdapterId,
    SeatAnswer, SeatControlMode, SeatHandle, SeatObservation, SeatOption, SeatPreflight,
    SeatQuestionCandidate, SeatResponse, SeatWriteFence, inferred_question_id,
    question_fingerprint,
};
use anyhow::{Context, Result, ensure};
use shenko_store::{
    SeatAnswerDecisionRecord, SeatAnswerDecisionState, SeatAnswerFact, SeatAnswerOutcome,
    SeatCapability, SeatConfidenceFact, SeatDecisionExpectation, SeatFleetEntry,
    SeatLeaseRequest, SeatLocation, SeatOptionFact, SeatQuestionFact, SeatQuestionRecord,
    SeatQuestionState, SeatRecord, SeatStatus, Store,
};
use shenko_types::commit::CommitRef;
use shenko_types::ids::{EntityId, LedgerSeq, RecordRevision, SeatIncarnation};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Mutex;

/// Durable bindings of one attached seat.
#[derive(Debug, Clone, Copy)]
pub struct SeatAttachment {
    /// The task this seat serves.
    pub task_id: EntityId,
    /// The durable seat record id.
    pub seat_record_id: EntityId,
    /// The v2 writer lease whose holder attached the seat.
    pub lease_id: EntityId,
}

struct LiveSeat {
    adapter: Arc<dyn SeatAdapter>,
    attachment: SeatAttachment,
    handle: SeatHandle,
    /// Semantic question id → durable question record id. Rebuilt by
    /// fingerprint match after a restart, so it is process-local only.
    durable_questions: Mutex<BTreeMap<String, EntityId>>,
}

/// Registry of every live seat in this process.
pub struct SeatRuntime {
    store: Arc<Store>,
    seats: Mutex<BTreeMap<String, LiveSeat>>,
    closed: AtomicBool,
    close_gate: Mutex<()>,
    close_error: Mutex<Option<String>>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SeatFleetView {
    #[serde(flatten)]
    pub seat: SeatFleetEntry,
    /// None means an attached transport could not be checked. Presence in the
    /// runtime registry alone never justifies a claim that it is alive.
    pub transport_live: Option<bool>,
    pub durable_only: bool,
    /// Honest ownership mode declared by the currently attached adapter
    /// (`tmux_tui` for existing tmux TUIs, never `claude_sdk`/`omp_rpc`).
    /// Omitted on durable-only records that have no attached adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub control_mode: Option<SeatControlMode>,
    /// True only when an attached adapter owns a structured SDK/RPC channel.
    /// Always `Some(false)` for attached existing tmux panes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sdk_owned: Option<bool>,
}

/// Request to attach an existing authorized tmux pane (local or SSH) and bind
/// it durably to a Shenko task and v2 writer lease.
#[derive(Debug, Clone)]
pub struct TmuxAttachRequest {
    /// Owning task that holds the durable seat and writer lease.
    pub task_id: EntityId,
    /// Pre-chosen seat record id (required for a new binding; mutually
    /// exclusive with `supersedes_seat_id`).
    pub seat_id: Option<EntityId>,
    /// Predecessor seat id when relocating existing work to a new pane.
    pub supersedes_seat_id: Option<EntityId>,
    /// Pre-chosen v2 writer lease id.
    pub lease_id: EntityId,
    /// Strictly increasing writer lease epoch (`> 0`).
    pub lease_epoch: u64,
    /// Exact input fence capability bound to the lease.
    pub fence_capability: String,
    /// Existing tmux target (`%pane_id` or `session:window.pane`).
    pub target: String,
    /// Explicit tmux server socket (`Default`, `Name(-L)`, or `Path(-S)`).
    pub socket: crate::TmuxSocket,
    /// `None` for local tmux; `Some(target)` for remote tmux over OpenSSH.
    pub ssh_target: Option<crate::SshTarget>,
}

/// Honest receipt of an existing tmux pane attachment.
#[derive(Debug, Clone, serde::Serialize)]
pub struct TmuxAttachReceipt {
    pub seat_id: EntityId,
    pub lease_id: EntityId,
    pub lease_epoch: u64,
    pub task_id: EntityId,
    pub location_id: String,
    pub location: SeatLocation,
    pub handle: SeatHandle,
    pub adapter: SeatAdapterId,
    pub adapter_version: String,
    pub control_mode: SeatControlMode,
    pub sdk_owned: bool,
    pub capability: SeatCapability,
    pub observed_agent_kind: Option<crate::SeatKind>,
    pub processes: Vec<String>,
}

/// Durable metadata paired with one live observed question.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ObservedQuestionBinding {
    pub semantic_question_id: String,
    pub durable_question_id: EntityId,
    pub question_revision: u64,
    pub question_record_revision: u64,
    pub fingerprint: String,
    pub state: String,
    pub seat_incarnation: u64,
    pub lease_epoch: u64,
}

/// One answer request, with the authority the decider acted under.
#[derive(Debug, Clone)]
pub struct SeatRespondRequest {
    /// The adapter-local location id of the seat.
    pub location_id: String,
    /// The semantic question id the observation reported.
    pub semantic_question_id: String,
    /// The decision itself.
    pub answer: SeatAnswer,
    /// Who decided: the subject, or a child with an explicit decision scope.
    pub deciding_actor: String,
    /// The delegation that gave the decider its decision scope.
    pub delegation_grant_ref: Option<String>,
    /// The authority revision the decision was made under.
    pub authority_revision: Option<u64>,
    /// The trusted operation that carries the effect.
    pub operation_id: EntityId,
    /// Optional caller-observed semantic question revision for CAS fencing.
    pub expected_question_revision: Option<u64>,
    /// Optional caller-observed question fingerprint for CAS fencing.
    pub expected_fingerprint: Option<String>,
    /// Optional caller-observed seat incarnation for CAS fencing.
    pub expected_seat_incarnation: Option<u64>,
    /// Optional caller-observed writer lease epoch for CAS fencing.
    pub expected_lease_epoch: Option<u64>,
}

/// What one answered question produced: the transport result and the durable
/// facts the answer left behind.
#[derive(Debug, Clone)]
pub struct SeatRespondOutcome {
    pub response: SeatResponse,
    /// The durable decision record.
    pub decision_id: EntityId,
    /// The durable question record the decision belongs to.
    pub question_id: EntityId,
    /// The decision's final state.
    pub decision_state: SeatAnswerDecisionState,
    /// The question's final state.
    pub question_state: SeatQuestionState,
    /// The digest of the exact bytes that were written (empty when nothing
    /// was written).
    pub effect_input_digest: String,
    /// Why the answer was not applied, when it was not.
    pub refusal: Option<String>,
}

/// What one startup reattachment pass did, R070.
#[derive(Debug, Default)]
pub struct SeatReattachReport {
    /// Live seats now reachable through the runtime again.
    pub reattached: Vec<SeatHandle>,
    /// Retained report field for callers. Restart recovery now refuses a
    /// changed occupant without mutating the original durable record, so
    /// this pass never adds an incarnation bump.
    pub incarnation_bumped: Vec<EntityId>,
    /// Seats that could not be reattached, with the reason. The durable
    /// records stay readable; nothing was rewritten, retired or re-opened.
    pub skipped: Vec<(EntityId, String)>,
}

impl SeatRuntime {
    pub fn new(store: Arc<Store>) -> Self {
        Self {
            store, seats: Mutex::new(BTreeMap::new()), closed: AtomicBool::new(false),
            close_gate: Mutex::new(()), close_error: Mutex::new(None),
        }
    }

    pub fn store(&self) -> Arc<Store> {
        Arc::clone(&self.store)
    }

    /// Attach one live adapter to its durable bindings. Returns the handle
    /// the adapter discovered; the runtime keys the seat by its location id.
    pub async fn attach(
        &self,
        adapter: Arc<dyn SeatAdapter>,
        attachment: SeatAttachment,
    ) -> Result<SeatHandle> {
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        ensure!(self.store.seat(attachment.seat_record_id)?
            .is_none_or(|seat| seat.read_only_operation.is_none()),
            "owner-selected local seats require exact read-only attachment");
        let mut discovered = adapter.discover().await.context("seat adapter discover 失败")?;
        ensure!(
            !discovered.is_empty(),
            "seat adapter 没有发现任何 seat"
        );
        let handle = discovered.remove(0);
        self.attach_handle(adapter, handle, attachment).await
    }

    /// Attach a specifically resolved [`SeatHandle`] to its durable bindings,
    /// rebinding any still-open durable questions from the Store.
    pub async fn attach_handle(
        &self,
        adapter: Arc<dyn SeatAdapter>,
        handle: SeatHandle,
        attachment: SeatAttachment,
    ) -> Result<SeatHandle> {
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        let stored_record = self.store.seat(attachment.seat_record_id)?;
        ensure!(
            stored_record
                .as_ref()
                .is_none_or(|seat| seat.read_only_operation.is_none()),
            "owner-selected local seats require exact read-only attachment"
        );
        let key = handle.location_id.clone();
        let mut seat = LiveSeat {
            adapter,
            attachment,
            handle: handle.clone(),
            durable_questions: Mutex::new(BTreeMap::new()),
        };
        if let Some(record) = &stored_record {
            self.rebind_durable_questions(record, &handle, &mut seat).await;
        }
        let mut seats = self.seats.lock().await;
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime closed during attach");
        ensure!(!seats.contains_key(&key), "a live seat already owns this location");
        seats.insert(key, seat);
        Ok(handle)
    }

    /// Discover/verify an existing authorized tmux pane (`%pane_id` or
    /// `session:window.pane`, local or SSH), durably bind its `SeatRecord` and
    /// v2 writer `SeatLease`, and attach it to this runtime.
    ///
    /// Always classifies the attached seat honestly as `adapter = "tmux"` /
    /// `control_mode = tmux_tui` (`sdk_owned = false`), even when the
    /// foreground program is `claude` or `omp`.
    pub async fn attach_existing_tmux(
        &self,
        request: TmuxAttachRequest,
    ) -> Result<TmuxAttachReceipt> {
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        ensure!(
            request.seat_id.is_some() != request.supersedes_seat_id.is_some(),
            "exactly one of seat_id (new seat) or supersedes_seat_id (relocate) is required"
        );
        ensure!(request.lease_epoch > 0, "seat lease_epoch must be > 0");
        ensure!(
            !request.fence_capability.is_empty() && request.fence_capability.len() <= 256,
            "seat fence_capability must be non-empty and <= 256 bytes"
        );
        let owning_task = self
            .store
            .get_task(request.task_id)?
            .with_context(|| format!("owning task missing: {}", request.task_id))?;
        ensure!(
            !owning_task.is_terminal() && owning_task.abort_request.is_none(),
            "owning task {} is terminal or aborting",
            request.task_id
        );
        let adapter = match request.ssh_target.clone() {
            Some(ssh_target) => {
                crate::seat::tmux::TmuxSeatAdapter::remote_socket(ssh_target, request.socket)?
            }
            None => crate::seat::tmux::TmuxSeatAdapter::local_socket(request.socket)?,
        };
        let resolved = adapter.resolve_handle(&request.target).await?;
        let capability = adapter.capability();
        let control_mode = adapter.control_mode();
        let seat_record_id = match (request.seat_id, request.supersedes_seat_id) {
            (Some(seat_id), None) => {
                self.store.register_seat(
                    seat_id,
                    request.task_id,
                    SeatAdapterId::Tmux.as_str(),
                    adapter.adapter_version(),
                    resolved.location.clone(),
                )?;
                seat_id
            }
            (None, Some(previous)) => {
                let record = self.store.relocate_seat(
                    previous,
                    request.task_id,
                    SeatAdapterId::Tmux.as_str(),
                    adapter.adapter_version(),
                    resolved.location.clone(),
                )?;
                record.seat_id
            }
            _ => unreachable!("exactly one of seat_id or supersedes_seat_id validated above"),
        };
        let lease = self.store.acquire_seat_lease(SeatLeaseRequest {
            lease_id: request.lease_id,
            seat_id: seat_record_id,
            holder_task_id: request.task_id,
            lease_epoch: request.lease_epoch,
            fence_capability: request.fence_capability,
        })?;
        // Pin either transport to the observed socket rather than allowing a
        // later environment/default-socket change to select another server.
        let pinned_adapter = match &resolved.location {
            SeatLocation::Tmux { local_identity: Some(identity), .. } => {
                Arc::new(crate::seat::tmux::TmuxSeatAdapter::local_socket(
                    crate::TmuxSocket::Path { path: identity.socket_path.clone() },
                )?)
            }
            SeatLocation::Tmux { remote_identity: Some(identity), .. } => {
                Arc::new(crate::seat::tmux::TmuxSeatAdapter::remote_socket(
                    request.ssh_target.context("remote tmux target missing")?,
                    crate::TmuxSocket::Path { path: identity.process.socket_path.clone() },
                )?)
            }
            _ => anyhow::bail!("original tmux process identity missing"),
        };
        let handle = self
            .attach_handle(
                pinned_adapter,
                resolved.handle.clone(),
                SeatAttachment {
                    task_id: request.task_id,
                    seat_record_id,
                    lease_id: lease.lease_id,
                },
            )
            .await?;
        Ok(TmuxAttachReceipt {
            seat_id: seat_record_id,
            lease_id: lease.lease_id,
            lease_epoch: lease.lease_epoch,
            task_id: request.task_id,
            location_id: handle.location_id.clone(),
            location: resolved.location,
            handle,
            adapter: SeatAdapterId::Tmux,
            adapter_version: crate::seat::tmux::TMUX_ADAPTER_VERSION.into(),
            control_mode,
            sdk_owned: control_mode.is_sdk_owned(),
            capability,
            observed_agent_kind: resolved.observed_agent_kind,
            processes: resolved.processes,
        })
    }

    /// Reattach a durable remote SSH tmux seat after restart using an explicit
    /// `SshTarget` (credentials/key paths are never stored in `SeatLocation`).
    pub async fn reattach_remote_tmux(
        &self,
        seat_id: EntityId,
        ssh_target: crate::SshTarget,
        socket: crate::TmuxSocket,
    ) -> Result<SeatHandle> {
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        let record = self
            .store
            .seat(seat_id)?
            .with_context(|| format!("durable seat missing: {seat_id}"))?;
        ensure!(record.status == SeatStatus::Active, "seat {seat_id} is retired");
        let SeatLocation::Tmux {
            host,
            pane_id,
            remote_identity,
            ..
        } = &record.location
        else {
            anyhow::bail!("seat {seat_id} is not a tmux seat");
        };
        ensure!(host != "local", "use reattach_active_seats for local tmux seats");
        let original = remote_identity.as_deref().context(
            "original remote tmux identity unavailable; historical seat remains durable-only",
        )?;
        original.validate()?;
        ensure!(original.foreground.is_some(),
            "original remote foreground identity unavailable; historical seat remains durable-only");
        let lease = self
            .store
            .seat_current_lease(seat_id)?
            .context("no current writer lease for remote tmux seat")?;
        ensure!(
            lease.is_writer_fence()
                && lease.is_current()
                && lease.holder_task_id == record.task_id
                && lease.acquired_at_incarnation == record.incarnation,
            "current lease is not a valid writer fence for remote tmux seat"
        );
        let adapter = crate::seat::tmux::TmuxSeatAdapter::remote_socket(
            ssh_target.clone(), socket,
        )?;
        ensure!(adapter.seat().host_label() == *host,
            "remote tmux SSH target differs from the original binding");
        ensure!(adapter.seat().remote_trust_digest()? == original.known_hosts_digest,
            "remote tmux SSH trust differs from the original binding");
        let resolved = adapter.resolve_handle(pane_id).await?;
        ensure!(
            resolved.location == record.location,
            "remote tmux original target, server, process, command or cwd changed since binding"
        );
        let adapter = Arc::new(crate::seat::tmux::TmuxSeatAdapter::remote_socket(
            ssh_target,
            crate::TmuxSocket::Path { path: original.process.socket_path.clone() },
        )?);
        let current = self.store.seat(seat_id)?.context("original remote seat disappeared")?;
        ensure!(current.record_revision == record.record_revision && current.status == SeatStatus::Active
            && self.store.seat_current_lease(seat_id)?.is_some_and(|current|
                current.lease_id == lease.lease_id && current.lease_epoch == lease.lease_epoch),
            "original remote seat or writer lease changed during reattachment");
        self.attach_handle(
            adapter,
            resolved.handle,
            SeatAttachment {
                task_id: record.task_id,
                seat_record_id: record.seat_id,
                lease_id: lease.lease_id,
            },
        )
        .await
    }

    /// Look up the attached location_id for a durable `seat_id`, if live in
    /// this runtime.
    pub async fn location_for_seat(&self, seat_id: EntityId) -> Option<String> {
        self.seats
            .lock()
            .await
            .values()
            .find(|live| live.attachment.seat_record_id == seat_id)
            .map(|live| live.handle.location_id.clone())
    }

    /// Return the adapter identity, control mode, and effective capability
    /// (honoring read-only attachments) for a live seat in this runtime.
    pub async fn seat_metadata(
        &self,
        location_id: &str,
    ) -> Result<(SeatAdapterId, SeatControlMode, SeatCapability, SeatAttachment)> {
        let (adapter, _handle, attachment) = self.live(location_id).await?;
        let mut capability = adapter.capability();
        if self
            .store
            .seat(attachment.seat_record_id)?
            .is_some_and(|record| record.read_only_operation.is_some())
        {
            capability.structured_answers = false;
            capability.steer = false;
            capability.interrupt = false;
            capability.resume = false;
            capability.notes.push(
                "Owner-selected attachment is observation-only; terminal input is refused durably."
                    .into(),
            );
        }
        Ok((adapter.adapter_id(), adapter.control_mode(), capability, attachment))
    }

    /// Return the current structured OMP session lifecycle snapshot when
    /// `location_id` is attached to a live managed [`OmpRpcSeat`].
    pub async fn omp_session_lifecycle(
        &self,
        location_id: &str,
    ) -> Option<crate::seat::omp_rpc::OmpSessionLifecycle> {
        let adapter = {
            let seats = self.seats.lock().await;
            Arc::clone(&seats.get(location_id)?.adapter)
        };
        let any = adapter.as_ref() as &dyn std::any::Any;
        let omp = any.downcast_ref::<crate::seat::omp_rpc::OmpRpcSeat>()?;
        Some(omp.session_lifecycle().await)
    }

    /// Return the current structured ACP dialogue snapshot when `location_id`
    /// is attached to a live managed [`crate::seat::acp::AcpSeat`].
    pub async fn acp_dialogue_snapshot(
        &self,
        location_id: &str,
    ) -> Option<crate::seat::acp::AcpDialogueSnapshot> {
        let adapter = {
            let seats = self.seats.lock().await;
            Arc::clone(&seats.get(location_id)?.adapter)
        };
        let any = adapter.as_ref() as &dyn std::any::Any;
        let acp = any.downcast_ref::<crate::seat::acp::AcpSeat>()?;
        Some(acp.dialogue_snapshot().await)
    }

    /// Resolve a live managed [`crate::seat::acp::AcpSeat`] and its durable
    /// attachment by `location_id`.
    pub async fn acp_seat(
        &self,
        location_id: &str,
    ) -> Result<(Arc<crate::seat::acp::AcpSeat>, SeatAttachment)> {
        let (adapter, _handle, attachment) = self.live(location_id).await?;
        let any: Arc<dyn std::any::Any + Send + Sync> = adapter;
        let acp = any
            .downcast::<crate::seat::acp::AcpSeat>()
            .map_err(|_| anyhow::anyhow!("seat {location_id} is not an ACP seat"))?;
        Ok((acp, attachment))
    }

    /// Resolve durable question metadata (durable id, question revision,
    /// fingerprint, state, seat incarnation, lease epoch) for a set of
    /// observed semantic question candidates on an attached seat.
    pub async fn observed_question_bindings(
        &self,
        location_id: &str,
        questions: &[SeatQuestionCandidate],
    ) -> Result<Vec<ObservedQuestionBinding>> {
        let seats = self.seats.lock().await;
        let Some(live) = seats.get(location_id) else {
            return Ok(Vec::new());
        };
        let durable_map = live.durable_questions.lock().await;
        let mut out = Vec::with_capacity(questions.len());
        for q in questions {
            let Some(&durable_id) = durable_map.get(&q.question_id) else {
                continue;
            };
            if let Some(record) = self.store.seat_question(durable_id)? {
                out.push(ObservedQuestionBinding {
                    semantic_question_id: q.question_id.clone(),
                    durable_question_id: record.question_id,
                    question_revision: record.question_revision,
                    question_record_revision: record.record_revision.0,
                    fingerprint: record.question.fingerprint,
                    state: record.state.as_str().to_string(),
                    seat_incarnation: record.seat_incarnation.0,
                    lease_epoch: record.lease_epoch,
                });
            }
        }
        Ok(out)
    }

    /// Rebuild only the original owner-request binding. The handle comes from
    /// its durable locator; no discovery, registration, new lease or process.
    /// This is transport admission, not authentication of an owner request.
    pub async fn attach_existing_local_read_only(
        &self,
        operation_id: EntityId,
        seat_id: EntityId,
        lease_id: EntityId,
    ) -> Result<SeatHandle> {
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        let record = self.store.seat(seat_id)?.context("original local seat missing")?;
        ensure!(seat_id == EntityId::derived("local-seat-attach-seat/v1", operation_id.to_string().as_bytes())
            && lease_id == EntityId::derived("local-seat-attach-lease/v1", operation_id.to_string().as_bytes()),
            "attachment must retain its original seat and lease identities");
        ensure!(record.status == SeatStatus::Active
            && record.read_only_operation == Some(operation_id), "original read-only seat changed");
        let lease = self.store.seat_lease(lease_id)?.context("original local lease missing")?;
        ensure!(lease.is_writer_fence() && lease.is_current() && lease.seat_id == seat_id
            && lease.holder_task_id == record.task_id
            && lease.acquired_at_incarnation == record.incarnation
            && self.store.seat_current_lease(seat_id)?.is_some_and(|current| current.lease_id == lease_id),
            "original local lease is no longer current");
        let handle = local_handle_for_location(&record.location)?;
        let socket = match &record.location {
            SeatLocation::Tmux {
                local_identity: Some(identity),
                ..
            } => crate::TmuxSocket::Path {
                path: identity.socket_path.clone(),
            },
            _ => crate::TmuxSocket::Default,
        };
        let adapter = Arc::new(crate::seat::tmux::TmuxSeatAdapter::local_socket(socket)?);
        ensure!(adapter.local_location(&handle).await? == record.location,
            "original local pane incarnation or locator changed");
        // A suspension in the physical observation cannot refresh authority.
        let current = self.store.seat(seat_id)?.context("original local seat disappeared")?;
        ensure!(current.record_revision == record.record_revision && current.status == SeatStatus::Active
            && current.location == record.location && current.read_only_operation == Some(operation_id)
            && self.store.seat_current_lease(seat_id)?.is_some_and(|current| current.lease_id == lease_id),
            "local attachment authority changed during observation");
        let mut live = LiveSeat {
            adapter, attachment: SeatAttachment { task_id: record.task_id, seat_record_id: seat_id, lease_id },
            handle: handle.clone(), durable_questions: Mutex::new(BTreeMap::new()),
        };
        self.rebind_durable_questions(&record, &handle, &mut live).await;
        let mut seats = self.seats.lock().await;
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime closed during attach");
        ensure!(self.store.seat(seat_id)?.is_some_and(|current|
            current.record_revision == record.record_revision && current.status == SeatStatus::Active
                && current.read_only_operation == Some(operation_id))
            && self.store.seat_current_lease(seat_id)?.is_some_and(|current| current.lease_id == lease_id),
            "original seat or lease changed before runtime registration");
        if let Some(existing) = seats.get(&handle.location_id) {
            ensure!(existing.attachment.seat_record_id == seat_id
                && existing.attachment.lease_id == lease_id
                && existing.attachment.task_id == record.task_id
                && existing.handle == handle, "another attachment owns this location");
            return Ok(existing.handle.clone());
        }
        seats.insert(handle.location_id.clone(), live);
        Ok(handle)
    }

    /// Read durable task seats and observe the transports already attached to
    /// this runtime. No attach, lease acquisition, input or question mutation.
    pub async fn fleet_view(&self, task_id: Option<EntityId>) -> Result<(Vec<SeatFleetView>, bool)> {
        let mut durable = self.store.seat_fleet_summary(task_id)?;
        let truncated = durable.len() > shenko_store::SEAT_FLEET_LIMIT;
        durable.truncate(shenko_store::SEAT_FLEET_LIMIT);
        let attached: BTreeMap<_, _> = self.seats.lock().await.values()
            .filter(|live| durable.iter().any(|seat| seat.seat_id == live.attachment.seat_record_id))
            .map(|live| (live.attachment.seat_record_id,
                (Arc::clone(&live.adapter), live.handle.clone())))
            .collect();
        let mut views = Vec::with_capacity(durable.len());
        for mut seat in durable {
            let (transport_live, control_mode, sdk_owned) = match attached.get(&seat.seat_id) {
                None => (Some(false), None, None),
                Some((adapter, handle)) => {
                    // The adapter declares what it can do; the fleet publishes
                    // those flags independently of transport liveness. An
                    // unattached durable record supplies no declaration.
                    let mut capability = adapter.capability();
                    if self.store.seat(seat.seat_id)?.is_some_and(|record| record.read_only_operation.is_some()) {
                        capability.structured_answers = false;
                        capability.steer = false;
                        capability.interrupt = false;
                        capability.resume = false;
                        capability.notes.push("Owner-selected attachment is observation-only; terminal input is refused durably.".into());
                    }
                    seat.capability = Some(capability);
                    let mode = adapter.control_mode();
                    let live = match tokio::time::timeout(
                        std::time::Duration::from_millis(500),
                        adapter.transport_live(handle),
                    ).await {
                        Ok(Ok(live)) => {
                            seat.last_observed_at = Some(chrono::Utc::now());
                            Some(live)
                        }
                        // A failed/deadline-limited observation is unknown,
                        // not evidence that a remote process stopped.
                        Ok(Err(_)) | Err(_) => None,
                    };
                    (live, Some(mode), Some(mode.is_sdk_owned()))
                }
            };
            views.push(SeatFleetView {
                seat,
                transport_live,
                durable_only: transport_live != Some(true),
                control_mode,
                sdk_owned,
            });
        }
        Ok((views, truncated))
    }

    /// Rebind one task's durable seats to live adapters after a restart —
    /// R070.
    ///
    /// For every *active* seat record of `task_id` the current writer lease
    /// is reused verbatim (no re-acquisition, so the lease can never displace
    /// a writer recorded elsewhere), and `durable_questions` is rebuilt from
    /// the durable question records: the semantic question id is recomputed
    /// deterministically from the stored fact (see
    /// [`semantic_question_id_for_fact`]), and [`SeatRuntime::observe`]
    /// additionally adopts any still-open stored question by fingerprint
    /// match, so a re-observed question never creates a duplicate durable
    /// record and `respond` can answer questions recorded before the
    /// restart.
    ///
    /// Only transports that outlive this process can be reattached: a local
    /// tmux pane. Managed OMP/Claude processes and SSH PTYs die with the
    /// process that spawned them, so their records stay durable-only and are
    /// reported as skipped — nothing is fabricated, retired or re-opened.
    /// The complete recorded local pane/server incarnation must match.
    /// Legacy missing identity, unavailable evidence and changed occupants
    /// stay durable-only; recovery never adopts today's occupant or rewrites
    /// the original record to make a stale attachment appear current.
    pub async fn reattach_from_store(&self, task_id: EntityId) -> Result<SeatReattachReport> {
        let mut report = SeatReattachReport::default();
        for record in self.store.seat_task_seats(task_id)? {
            self.reattach_record(record, &mut report).await;
        }
        Ok(report)
    }

    /// Startup rebuild: reattach every active seat record in the store,
    /// regardless of which task owns it (R070).
    pub async fn reattach_active_seats(&self) -> Result<SeatReattachReport> {
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        let mut report = SeatReattachReport::default();
        for record in self.store.active_seat_records()? {
            self.reattach_record(record, &mut report).await;
        }
        Ok(report)
    }

    async fn reattach_record(&self, record: SeatRecord, report: &mut SeatReattachReport) {
        let skip = |report: &mut SeatReattachReport, reason: String| {
            report.skipped.push((record.seat_id, reason));
        };
        if record.status != SeatStatus::Active {
            return skip(report, format!("seat retired at {}", record.updated_commit.seq.0));
        }
        let SeatLocation::Tmux { host, pane_id, local_identity, .. } = &record.location else {
            // The managed process (OMP, Claude) or PTY belonged to the
            // process that spawned it; the durable record is the authority
            // and a live transport is never re-opened implicitly.
            return skip(report, "managed transport died with the previous process; durable record only".into());
        };
        if host != "local" {
            return skip(report, "remote tmux reattach needs an SSH binding the location does not carry".into());
        }
        let Some(expected_identity) = local_identity else {
            return skip(report, "legacy local tmux locator has no original process/server identity; explicit fresh binding required".into());
        };
        if let Err(error) = expected_identity.validate() {
            return skip(report, format!("stored local tmux identity is invalid: {error:#}"));
        }
        let Some(lease) = (match self.store.seat_current_lease(record.seat_id) {
            Ok(lease) => lease,
            Err(error) => return skip(report, format!("lease lookup failed: {error:#}")),
        }) else {
            return skip(report, "no current writer lease".into());
        };
        if !lease.is_writer_fence() || lease.holder_task_id != record.task_id
            || lease.acquired_at_incarnation != record.incarnation {
            return skip(report, "current lease is not a writer fence for this task".into());
        }
        if let Some(operation_id) = record.read_only_operation {
            return match self.attach_existing_local_read_only(operation_id, record.seat_id, lease.lease_id).await {
                Ok(handle) => report.reattached.push(handle),
                Err(error) => skip(report, format!("original read-only attachment unavailable: {error:#}")),
            };
        }
        let adapter = match crate::seat::tmux::TmuxSeatAdapter::local_socket(
            crate::TmuxSocket::Path {
                path: expected_identity.socket_path.clone(),
            },
        ) {
            Ok(adapter) => Arc::new(adapter),
            Err(error) => return skip(report, format!("stored tmux socket path invalid: {error:#}")),
        };
        let handle = match local_handle_for_location(&record.location) {
            Ok(handle) => handle,
            Err(error) => return skip(report, format!("stored local tmux locator invalid: {error:#}")),
        };
        let observed_location = match adapter.local_location(&handle).await {
            Ok(location) => location,
            Err(error) => return skip(report, format!("pane {pane_id} unavailable or changed: {error:#}")),
        };
        if observed_location != record.location {
            return skip(report, "local tmux locator or process/server incarnation changed; original seat remains durable-only".into());
        }
        // Verify foreground did not drop back to a bare shell when the original
        // seat was an active non-shell TUI program.
        if let SeatLocation::Tmux { current_command, .. } = &record.location
            && !crate::ssh_exec::is_shell_or_wrapper(current_command)
            && let Ok(pane) = adapter.seat().resolve_pane(pane_id).await
            && let Ok((_, kind)) = adapter.seat().inspect_pane_foreground(&pane).await
            && kind.is_none()
        {
            return skip(
                report,
                "local tmux foreground returned to shell; original seat remains durable-only".into(),
            );
        }
        let mut live_seat = LiveSeat {
            adapter,
            attachment: SeatAttachment {
                task_id: record.task_id,
                seat_record_id: record.seat_id,
                lease_id: lease.lease_id,
            },
            handle: handle.clone(),
            durable_questions: Mutex::new(BTreeMap::new()),
        };
        self.rebind_durable_questions(&record, &handle, &mut live_seat).await;
        let mut seats = self.seats.lock().await;
        if self.closed.load(Ordering::Acquire) {
            return skip(report, "seat runtime closed during reattach".into());
        }
        if seats.contains_key(&handle.location_id) {
            return skip(report, format!("location {} already attached", handle.location_id));
        }
        seats.insert(handle.location_id.clone(), live_seat);
        report.reattached.push(handle);
    }

    /// Rebuild `durable_questions` for a reattached seat from the durable
    /// question records. The semantic id is recomputed deterministically —
    /// the fingerprint-level identity is the stored
    /// `SeatQuestionFact.fingerprint` produced by `question_fingerprint`
    /// over kind/text/options/request ids, while the semantic id is derived
    /// by `semantic_question_id_for_fact` (the `inferred_question_id` hash
    /// for terminal-inferred questions, the adapter's request id for native
    /// ones). Records whose source never produced a recomputable semantic
    /// id are left for `observe`'s fingerprint adoption instead of being
    /// mapped under a fabricated key.
    async fn rebind_durable_questions(
        &self,
        record: &SeatRecord,
        handle: &SeatHandle,
        live_seat: &mut LiveSeat,
    ) {
        let questions = match self.store.seat_questions(record.seat_id) {
            Ok(questions) => questions,
            Err(error) => {
                tracing::warn!(
                    seat_id = %record.seat_id,
                    error = format!("{error:#}"),
                    "seat reattach: durable questions could not be read"
                );
                return;
            }
        };
        let mut durable = live_seat.durable_questions.lock().await;
        for question in questions {
            if question.state.is_closed() {
                continue;
            }
            if let Some(semantic_id) = semantic_question_id_for_fact(handle, &question.question) {
                durable.insert(semantic_id, question.question_id);
            }
        }
    }

    async fn live(
        &self,
        location_id: &str,
    ) -> Result<(Arc<dyn SeatAdapter>, SeatHandle, SeatAttachment)> {
        let seats = self.seats.lock().await;
        ensure!(!self.closed.load(Ordering::Acquire), "seat runtime is closed");
        let seat = seats
            .get(location_id)
            .with_context(|| format!("seat 未挂接到运行时：{location_id}"))?;
        Ok((Arc::clone(&seat.adapter), seat.handle.clone(), seat.attachment))
    }

    /// Observe one seat. New questions are durably recorded before the
    /// observation is returned; the observation carries the same candidates
    /// the adapter produced, with their durable ids resolvable through
    /// [`SeatRuntime::respond`].
    ///
    /// A question whose meaning changed is a *new* revision: the old record
    /// is superseded and the new one gets its own durable id, because the
    /// answer to the old wording is not an answer to the new one. A closed
    /// question that reappears also gets a new durable id.
    pub async fn observe(&self, location_id: &str) -> Result<SeatObservation> {
        let (adapter, handle, attachment) = self.live(location_id).await?;
        let mut observation = adapter.observe(&handle).await?;
        let mut unknown = observation.unknown.clone();
        let seats = self.seats.lock().await;
        let Some(live) = seats.get(location_id) else {
            return Ok(observation);
        };
        for question in &observation.questions {
            let fingerprint = question_fingerprint(question);
            let mut durable = live.durable_questions.lock().await;
            // The semantic id is a live-adapter key, never a durable fact:
            // after a restart (or before any rebind ran) the durable map can
            // be empty even though this exact question is already recorded.
            // Fingerprint equality — the same `question_fingerprint` the
            // adapter computes — is the stored identity of the question, so
            // a still-open durable record with the same fingerprint is this
            // question and is adopted instead of duplicated.
            let mut existing = durable
                .get(&question.question_id)
                .and_then(|id| self.store.seat_question(*id).ok().flatten());
            if existing.is_none() {
                existing = self
                    .store
                    .seat_questions(attachment.seat_record_id)?
                    .into_iter()
                    .find(|record| {
                        record.question.fingerprint == fingerprint && !record.state.is_closed()
                    })
                    .inspect(|record| {
                        durable.insert(question.question_id.clone(), record.question_id);
                    });
            }
            let mut superseded: Option<(EntityId, RecordRevision)> = None;
            match &existing {
                Some(record)
                    if record.question.fingerprint == fingerprint
                        && record.question.selected_option == question.selected_option
                        && !record.state.is_closed() =>
                {
                    // The same question with unchanged selection: the durable record stays.
                    continue;
                }
                Some(record) => {
                    // The wording or observed selection changed, or the question
                    // was closed and appeared again: this is a new question identity.
                    superseded = Some((record.question_id, record.record_revision));
                }
                None => {}
            }
            let record = SeatQuestionRecord {
                schema_version: 2,
                question_id: EntityId::new(),
                seat_id: attachment.seat_record_id,
                task_id: attachment.task_id,
                seat_incarnation: shenko_types::ids::SeatIncarnation(0),
                task_revision: shenko_types::ids::TaskRevision(0),
                lease_id: attachment.lease_id,
                lease_epoch: 0,
                question_revision: 0,
                question: fact_from_candidate(question)?,
                state: SeatQuestionState::Open,
                record_revision: RecordRevision(0),
                created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
                updated_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
            };
            match self.store.open_seat_question(record) {
                Ok(committed) => {
                    if let Some((old_id, old_revision)) = superseded {
                        // The old revision keeps its history and is closed as
                        // superseded; it is never silently rewritten.
                        let _ = self.store.mark_seat_question_state(
                            old_id,
                            old_revision,
                            &[SeatQuestionState::Open],
                            SeatQuestionState::Superseded,
                        );
                    }
                    durable.insert(question.question_id.clone(), committed.question_id);
                }
                Err(error) => {
                    // The question could not be made durable, so it can never
                    // be answered. The observation says so instead of
                    // pretending the question is available.
                    unknown.push(format!(
                        "问题未能持久化，因此不可回答：{}",
                        format!("{error:#}")
                    ));
                }
            }
        }
        observation.unknown = unknown;
        Ok(observation)
    }

    /// Answer one open question on one seat.
    ///
    /// The order is what makes the answer
    /// safe: the durable decision is committed *before* any input reaches
    /// the remote side, the live state is re-checked immediately before the
    /// write, the exact effect is armed with its digest, and the transport
    /// runs outside every database transaction. A crash at any point leaves a
    /// durable fact — `decision_committed`, `responding` or a terminal
    /// decision — and the answer is never replayed.
    pub async fn respond(&self, request: SeatRespondRequest) -> Result<SeatRespondOutcome> {
        let (adapter, handle, attachment) = self.live(&request.location_id).await?;
        let durable_id = {
            let seats = self.seats.lock().await;
            let live = seats
                .get(&request.location_id)
                .with_context(|| format!("seat 未挂接到运行时：{}", request.location_id))?;
            let durable = live.durable_questions.lock().await;
            *durable
                .get(&request.semantic_question_id)
                .with_context(|| {
                    format!(
                        "问题在运行时中没有持久记录：{}",
                        request.semantic_question_id
                    )
                })?
        };

        // The writer fence is re-verified before anything is decided: a
        // lease that is not a current v2 writer fence never reaches the
        // transport.
        let lease = self
            .store
            .check_seat_write(attachment.lease_id, attachment.task_id)
            .context("seat 写预检失败（lease 非当前或非 v2 fence）")?;
        let question = self
            .store
            .seat_question(durable_id)?
            .with_context(|| format!("持久问题记录不存在：{durable_id}"))?;
        let seat = self
            .store
            .seat(attachment.seat_record_id)?
            .with_context(|| format!("持久 seat 记录不存在：{}", attachment.seat_record_id))?;
        let task = self
            .store
            .get_task(attachment.task_id)?
            .with_context(|| format!("持久 task 记录不存在：{}", attachment.task_id))?;
        let candidate = candidate_from_fact(&request.semantic_question_id, &question.question)?;
        if let Some(expected_fp) = request.expected_fingerprint.as_deref() {
            ensure!(
                question.question.fingerprint == expected_fp,
                "stale_question: question fingerprint mismatch (expected {expected_fp}, actual {})",
                question.question.fingerprint
            );
        }
        if let Some(expires_at_ms) = candidate.expires_at_ms
            && chrono::Utc::now().timestamp_millis() >= expires_at_ms
        {
            let _ = self.store.mark_seat_question_state(
                durable_id,
                question.record_revision,
                &[SeatQuestionState::Open],
                SeatQuestionState::Expired,
            );
            anyhow::bail!("seat_question_expired: question {durable_id} expired before decision");
        }
        let expected_question_revision = request
            .expected_question_revision
            .unwrap_or(question.question_revision);
        let expected_seat_incarnation = request
            .expected_seat_incarnation
            .map(SeatIncarnation)
            .unwrap_or(seat.incarnation);
        let expected_lease_epoch = request
            .expected_lease_epoch
            .unwrap_or(lease.lease_epoch);
        let expectation = SeatDecisionExpectation {
            question_revision: expected_question_revision,
            question_record_revision: question.record_revision,
            seat_incarnation: expected_seat_incarnation,
            seat_revision: seat.record_revision,
            task_revision: task.task_revision,
            lease_epoch: expected_lease_epoch,
        };
        let decision = SeatAnswerDecisionRecord {
            schema_version: 2,
            decision_id: EntityId::new(),
            question_id: durable_id,
            seat_id: attachment.seat_record_id,
            task_id: attachment.task_id,
            lease_id: attachment.lease_id,
            lease_epoch: expectation.lease_epoch,
            fence_capability: lease.fence_capability.clone(),
            expected_question_revision: expectation.question_revision,
            expected_question_record_revision: expectation.question_record_revision,
            expected_seat_incarnation: expectation.seat_incarnation,
            expected_seat_revision: expectation.seat_revision,
            expected_task_revision: expectation.task_revision,
            deciding_actor: request.deciding_actor.clone(),
            delegation_grant_ref: request.delegation_grant_ref.clone(),
            authority_revision: request.authority_revision,
            answer: SeatAnswerFact {
                option_id: request.answer.option_id.clone(),
                text: request.answer.text.clone(),
                allow: request.answer.allow,
                reason: request.answer.reason.clone(),
            },
            exact_effect_input_digest: String::new(),
            transport: None,
            confirmation: None,
            closure_evidence: None,
            operation_id: None,
            state: SeatAnswerDecisionState::Committed,
            record_revision: RecordRevision(0),
            created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
            updated_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
        };
        // 1. The durable claim: no input has been sent yet, and a stale
        //    question, seat, task or writer epoch is refused here.
        let decision = self
            .store
            .commit_seat_answer_decision(&expectation, decision)?;
        // The claim moved the question to `decision_committed`, which bumped
        // its row revision. Every later compare-and-swap uses the revision
        // that the claim actually produced.
        let question = self
            .store
            .seat_question(durable_id)?
            .with_context(|| format!("持久问题记录不存在：{durable_id}"))?;

        let fence = SeatWriteFence {
            lease_id: attachment.lease_id,
            lease_epoch: lease.lease_epoch,
            fence_capability: lease.fence_capability.clone(),
            seat_id: attachment.seat_record_id,
            seat_incarnation: seat.incarnation,
            task_id: attachment.task_id,
            task_revision: task.task_revision,
            question_id: durable_id,
            question_revision: question.question_revision,
            question_record_revision: question.record_revision,
        };

        // 2. The exact bytes. `None` means the decision cannot be mapped to
        //    an effect without guessing: nothing is written.
        let (plan, refusal) = match adapter.plan_effect(&handle, &candidate, &request.answer).await {
            Ok(Some(plan)) => (Some(plan), None),
            Ok(None) => (
                None,
                Some("无法在不猜测的前提下把这个决定映射为远端输入；未写入任何内容".to_string()),
            ),
            Err(error) => (
                None,
                Some(format!("无法把这个决定映射为远端输入：{error:#}")),
            ),
        };

        let Some(plan) = plan else {
            let reason = refusal.unwrap_or_default();
            let (decision, question) = self.store.complete_seat_answer_decision(
                decision.decision_id,
                SeatAnswerOutcome::NotSent { reason: reason.clone() },
            )?;
            return Ok(SeatRespondOutcome {
                response: SeatResponse {
                    adapter: adapter.adapter_id(),
                    transport: crate::seat::AnswerTransport::None,
                    confirmation: AnswerConfirmation::NotSent { reason: reason.clone() },
                    detail: None,
                },
                decision_id: decision.decision_id,
                question_id: question.question_id,
                decision_state: decision.state,
                question_state: question.state,
                effect_input_digest: String::new(),
                refusal: Some(reason),
            });
        };

        // 3. Re-check the live state right before the write.
        let preflight = adapter
            .preflight(&handle, &candidate, &plan)
            .await
            .map_err(|error| anyhow::anyhow!("seat preflight 失败：{error:#}"))?;
        if let SeatPreflight::Refused { kind, reason } = preflight {
            // The question may be gone on the remote side; that is a durable
            // fact about the question, not only a refusal of this write.
            if kind == PreflightRefusalKind::QuestionGone {
                let _ = self.store.mark_seat_question_state(
                    durable_id,
                    question.record_revision,
                    &[SeatQuestionState::DecisionCommitted],
                    SeatQuestionState::ExternallyResolved,
                );
            }
            let (decision, question) = self.store.complete_seat_answer_decision(
                decision.decision_id,
                SeatAnswerOutcome::NotSent { reason: reason.clone() },
            )?;
            return Ok(SeatRespondOutcome {
                response: SeatResponse {
                    adapter: adapter.adapter_id(),
                    transport: plan.transport,
                    confirmation: AnswerConfirmation::NotSent { reason: reason.clone() },
                    detail: Some("现场复核拒绝了这次写入；没有向远端发送任何内容".into()),
                },
                decision_id: decision.decision_id,
                question_id: question.question_id,
                decision_state: decision.state,
                question_state: question.state,
                effect_input_digest: String::new(),
                refusal: Some(reason),
            });
        }

        // 4. Arm the exact effect: from here it may have been sent.
        let armed = self.store.arm_seat_answer_decision(
            decision.decision_id,
            question.record_revision,
            plan.digest.clone(),
            request.operation_id,
        )?;

        // 5. The transport, outside every database transaction.
        let response = match adapter.execute_effect(&handle, &plan, &fence).await {
            Ok(response) => response,
            Err(error) => {
                // The write may or may not have reached the remote side: the
                // outcome is unknown, and it is never replayed. Use the same
                // durable close-out path as a returned Unknown response, so
                // a close failure retains Armed rather than escaping as a
                // pre-send error to the native handler.
                SeatResponse {
                    adapter: adapter.adapter_id(),
                    transport: plan.transport,
                    confirmation: AnswerConfirmation::Unknown {
                        reason: format!("传输结果未知：{error:#}"),
                    },
                    detail: None,
                }
            }
        };

        // 6. The evidence the remote side produced.
        let outcome = match &response.confirmation {
            AnswerConfirmation::Confirmed => SeatAnswerOutcome::Answered {
                evidence: response
                    .detail
                    .clone()
                    .unwrap_or_else(|| "远端确认了这次回答".into()),
            },
            AnswerConfirmation::Unconfirmed => SeatAnswerOutcome::AnswerUnknown {
                reason: response
                    .detail
                    .clone()
                    .unwrap_or_else(|| "写入完成但没有观察到远端确认".into()),
            },
            AnswerConfirmation::Unknown { reason } => {
                SeatAnswerOutcome::AnswerUnknown {
                    reason: response.detail.as_ref()
                        .map_or_else(|| reason.clone(), |detail| format!("{reason}\n{detail}")),
                }
            }
            AnswerConfirmation::Rejected { reason } => {
                SeatAnswerOutcome::Rejected { reason: reason.clone() }
            }
            AnswerConfirmation::NotSent { reason } => {
                SeatAnswerOutcome::NotSent { reason: reason.clone() }
            }
        };
        let (decision, question) = match self
            .store
            .complete_seat_answer_decision(armed.decision_id, outcome)
        {
            Ok(closed) => closed,
            Err(error) => {
                // The effect was armed; the durable close-out failed.
                // The decision stays `armed`, which is the honest fact: the
                // effect may have been applied and is never replayed.
                let reason = format!("效果已 armed，但持久化收尾失败：{error:#}");
                return Ok(SeatRespondOutcome {
                    response,
                    decision_id: armed.decision_id,
                    question_id: durable_id,
                    decision_state: armed.state,
                    question_state: SeatQuestionState::Responding,
                    effect_input_digest: armed.exact_effect_input_digest,
                    refusal: Some(reason),
                });
            }
        };
        let refusal = match decision.state {
            SeatAnswerDecisionState::Answered => None,
            SeatAnswerDecisionState::AnswerUnknown => Some(
                decision
                    .closure_evidence
                    .clone()
                    .unwrap_or_else(|| "答案是否生效未知".into()),
            ),
            SeatAnswerDecisionState::Rejected => decision.closure_evidence.clone(),
            SeatAnswerDecisionState::NotSent => decision.closure_evidence.clone(),
            SeatAnswerDecisionState::Committed | SeatAnswerDecisionState::Armed => None,
        };
        Ok(SeatRespondOutcome {
            response,
            decision_id: decision.decision_id,
            question_id: question.question_id,
            decision_state: decision.state,
            question_state: question.state,
            effect_input_digest: decision.exact_effect_input_digest,
            refusal,
        })
    }

    /// Type free text into a seat (steer), under the same writer fence.
    pub async fn submit(&self, location_id: &str, text: &str) -> Result<SeatResponse> {
        let (adapter, handle, attachment) = self.live(location_id).await?;
        let lease = self
            .store
            .check_seat_write(attachment.lease_id, attachment.task_id)
            .context("seat 写预检失败（lease 非当前或非 v2 fence）")?;
        let seat = self
            .store
            .seat(attachment.seat_record_id)?
            .with_context(|| format!("持久 seat 记录不存在：{}", attachment.seat_record_id))?;
        let task = self
            .store
            .get_task(attachment.task_id)?
            .with_context(|| format!("持久 task 记录不存在：{}", attachment.task_id))?;
        let fence = SeatWriteFence {
            lease_id: attachment.lease_id,
            lease_epoch: lease.lease_epoch,
            fence_capability: lease.fence_capability.clone(),
            seat_id: attachment.seat_record_id,
            seat_incarnation: seat.incarnation,
            task_id: attachment.task_id,
            task_revision: task.task_revision,
            question_id: EntityId::nil(),
            question_revision: 0,
            question_record_revision: RecordRevision(0),
        };
        adapter.submit(&handle, text, &fence).await
    }

    /// Interrupt the remote agent (Ctrl-C class), under the same writer fence.
    pub async fn interrupt(&self, location_id: &str) -> Result<SeatResponse> {
        let (adapter, handle, attachment) = self.live(location_id).await?;
        let lease = self
            .store
            .check_seat_write(attachment.lease_id, attachment.task_id)
            .context("seat 写预检失败（lease 非当前或非 v2 fence）")?;
        let seat = self
            .store
            .seat(attachment.seat_record_id)?
            .with_context(|| format!("持久 seat 记录不存在：{}", attachment.seat_record_id))?;
        let task = self
            .store
            .get_task(attachment.task_id)?
            .with_context(|| format!("持久 task 记录不存在：{}", attachment.task_id))?;
        let fence = SeatWriteFence {
            lease_id: attachment.lease_id,
            lease_epoch: lease.lease_epoch,
            fence_capability: lease.fence_capability.clone(),
            seat_id: attachment.seat_record_id,
            seat_incarnation: seat.incarnation,
            task_id: attachment.task_id,
            task_revision: task.task_revision,
            question_id: EntityId::nil(),
            question_revision: 0,
            question_record_revision: RecordRevision(0),
        };
        adapter.interrupt(&handle, &fence).await
    }

    /// Detach a seat. PTY and managed RPC seats observe their close-time
    /// facts and stop their child process; other adapters simply stop being
    /// reachable through the runtime.
    pub async fn detach(&self, location_id: &str) -> Result<()> {
        let _gate = self.close_gate.lock().await;
        let mut seats = self.seats.lock().await;
        if let Some(seat) = seats.get(location_id) {
            close_adapter(seat.adapter.as_ref()).await?;
        }
        seats.remove(location_id);
        Ok(())
    }

    /// Close generation admission, stop each owned transport and await its
    /// reader/process barrier. Durable questions and unknown effects remain.
    pub async fn close(&self) -> Result<()> {
        self.closed.store(true, Ordering::Release);
        let _gate = self.close_gate.lock().await;
        let mut seats = self.seats.lock().await;
        let mut errors = self.close_error.lock().await.iter().cloned().collect::<Vec<_>>();
        // Keep the owners in the runtime until their barriers finish. If this
        // close future is cancelled, the next closer still owns every handle.
        for seat in seats.values() {
            if let Err(error) = close_adapter(seat.adapter.as_ref()).await {
                errors.push(format!("seat {}: {error:#}", seat.attachment.seat_record_id));
            }
        }
        if !errors.is_empty() {
            let error = errors.join("; ");
            *self.close_error.lock().await = Some(error.clone());
            anyhow::bail!("seat teardown did not complete: {error}");
        }
        seats.clear();
        Ok(())
    }
}

#[cfg(test)]
mod remote_reopen_tests {
    use super::*;
    use shenko_store::{RemoteTmuxIdentity, TmuxForegroundIdentity, TmuxProcessIdentity};
    use shenko_types::object::Digest;

    #[tokio::test]
    async fn remote_reopen_refuses_missing_original_identity_or_target_trust_drift() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-remote-reopen-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let database = dir.join("store.db");
        let cas = dir.join("cas");
        let trust_path = dir.join("known_hosts");
        // Deliberately no SSH peer or credentials. These refusals must occur
        // before any transport, while the original Store facts survive reopen.
        std::fs::write(&trust_path, b"changed public host trust")?;
        let store = Store::open(database.clone(), cas.clone())?;
        let task = EntityId::new();
        let input = store.cas.seal_object(b"remote reopen owner", "text/plain", "fixture", "raw", 1)?.object;
        let mut batch = shenko_types::store::WriteBatch::new();
        batch.task_upserts.push(shenko_types::task::TaskRecord::subject_root(task,
            EntityId::new(), input, CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO)));
        store.commit(batch)?;
        let original = RemoteTmuxIdentity {
            known_hosts_digest: Digest::blake3(b"original public host trust"),
            process: TmuxProcessIdentity { boot_id: "boot-a".into(), pane_pid: 41,
                pane_start_ticks: 123, server_pid: 20, server_start_ticks: 80,
                socket_path: "/owned/tmux.sock".into() },
            foreground: Some(TmuxForegroundIdentity { pid: 57, start_ticks: 300,
                session_id: 41, tty_number: 34816 }),
        };
        let location = |pane: &str, remote_identity| SeatLocation::Tmux {
            host: "fixture@unreachable.invalid:22".into(), session: "owned".into(),
            window: 0, pane: 1, pane_id: pane.into(), cwd: "/project".into(),
            current_command: "omp".into(), local_identity: None, remote_identity,
        };
        let legacy = store.register_seat(EntityId::new(), task, "tmux", "tmux-capture-v1",
            location("%4", None))?;
        let mut pane_only = original.clone();
        pane_only.foreground = None;
        let pane_only = store.register_seat(EntityId::new(), task, "tmux", "tmux-capture-v1",
            location("%6", Some(Box::new(pane_only))))?;
        let recorded = store.register_seat(EntityId::new(), task, "tmux", "tmux-capture-v1",
            location("%5", Some(Box::new(original))))?;
        let lease = store.acquire_seat_lease(SeatLeaseRequest { lease_id: EntityId::new(),
            seat_id: recorded.seat_id, holder_task_id: task, lease_epoch: 1,
            fence_capability: "tmux.send-keys:%5".into() })?;
        drop(store);
        let store = Arc::new(Store::open(database, cas)?);
        let runtime = SeatRuntime::new(Arc::clone(&store));
        let target = crate::SshTarget { host: "unreachable.invalid".into(), user: "fixture".into(),
            known_hosts_path: Some(trust_path), ..crate::SshTarget::default() };
        let error = runtime.reattach_remote_tmux(legacy.seat_id, target.clone(),
            crate::TmuxSocket::Default).await.unwrap_err();
        assert!(format!("{error:#}").contains("historical seat remains durable-only"));
        let error = runtime.reattach_remote_tmux(pane_only.seat_id, target.clone(),
            crate::TmuxSocket::Default).await.unwrap_err();
        assert!(format!("{error:#}").contains("original remote foreground identity unavailable"));
        let mut different = target.clone();
        different.host = "different.invalid".into();
        let error = runtime.reattach_remote_tmux(recorded.seat_id, different,
            crate::TmuxSocket::Default).await.unwrap_err();
        assert!(format!("{error:#}").contains("SSH target differs"));
        let error = runtime.reattach_remote_tmux(recorded.seat_id, target,
            crate::TmuxSocket::Default).await.unwrap_err();
        assert!(format!("{error:#}").contains("SSH trust differs"));
        assert_eq!(serde_json::to_value(store.seat(legacy.seat_id)?.unwrap())?, serde_json::to_value(legacy)?);
        assert_eq!(serde_json::to_value(store.seat(pane_only.seat_id)?.unwrap())?, serde_json::to_value(pane_only)?);
        assert_eq!(serde_json::to_value(store.seat(recorded.seat_id)?.unwrap())?, serde_json::to_value(recorded)?);
        assert_eq!(serde_json::to_value(store.seat_lease(lease.lease_id)?.unwrap())?, serde_json::to_value(lease)?);
        let (fleet, _) = runtime.fleet_view(Some(task)).await?;
        assert_eq!(fleet.len(), 3);
        assert!(fleet.iter().all(|entry| entry.durable_only));
        runtime.close().await?;
        drop(runtime);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}

pub(crate) fn local_handle_for_location(location: &SeatLocation) -> Result<SeatHandle> {
    let SeatLocation::Tmux { host, pane_id, cwd, current_command,
        local_identity: Some(identity), .. } = location else {
        anyhow::bail!("original complete local tmux locator required");
    };
    ensure!(host == "local" && pane_id.starts_with('%')
        && pane_id.len() > 1 && pane_id[1..].bytes().all(|byte| byte.is_ascii_digit()),
        "invalid exact local pane selector");
    identity.validate()?;
    Ok(SeatHandle {
        location_id: pane_id.clone(), adapter: crate::seat::SeatAdapterId::Tmux,
        adapter_version: crate::seat::tmux::TMUX_ADAPTER_VERSION.into(), host: host.clone(),
        cwd: Some(cwd.clone()), remote_session_id: None, current_command: Some(current_command.clone()),
        process_identity: Some(crate::seat::ProcessIdentity {
            pid: Some(identity.pane_pid), start_token: Some(serde_json::to_string(identity)?),
            executable: Some(current_command.clone()),
        }),
    })
}

async fn close_adapter(adapter: &dyn SeatAdapter) -> Result<()> {
    let any = adapter as &dyn std::any::Any;
    if let Some(pty) = any.downcast_ref::<crate::seat::ssh_pty::SshPtySeat>() {
        pty.close().await?;
    } else if let Some(omp) = any.downcast_ref::<crate::seat::omp_rpc::OmpRpcSeat>() {
        omp.close().await?;
    } else if let Some(claude) = any.downcast_ref::<crate::seat::claude_sdk::ClaudeSdkSeat>() {
        claude.close().await?;
    } else if let Some(acp) = any.downcast_ref::<crate::seat::acp::AcpSeat>() {
        acp.close().await?;
    }
    Ok(())
}

fn fact_from_candidate(question: &SeatQuestionCandidate) -> Result<SeatQuestionFact> {
    Ok(SeatQuestionFact {
        source_kind: question.source_kind.as_str().to_string(),
        question_kind: question.question_kind.as_str().to_string(),
        native_request_id: question.native_request_id.clone(),
        native_tool_use_id: question.native_tool_use_id.clone(),
        native_payload: question.native_payload.clone(),
        title: question.title.clone(),
        text: question.text.clone(),
        options: question
            .options
            .iter()
            .map(|option| SeatOptionFact {
                option_id: option.option_id.clone(),
                label: option.label.clone(),
                meaning: option.meaning.clone(),
                native_value: option.native_value.clone(),
            })
            .collect(),
        selected_option: question.selected_option.clone(),
        confidence: SeatConfidenceFact {
            level: question.confidence.level.as_str().to_string(),
            basis: question.confidence.basis.clone(),
        },
        unknown: question.unknown.clone(),
        observed_screen_revision: question.observed_screen_revision,
        expires_at_ms: question.expires_at_ms.map(u64::try_from).transpose()
            .context("seat expiry precedes Unix epoch")?,
        fingerprint: question_fingerprint(question),
    })
}

fn candidate_from_fact(
    semantic_id: &str,
    fact: &SeatQuestionFact,
) -> Result<SeatQuestionCandidate> {
    Ok(SeatQuestionCandidate {
        question_id: semantic_id.to_string(),
        source_kind: crate::seat::QuestionSourceKind::parse(&fact.source_kind)
            .unwrap_or(crate::seat::QuestionSourceKind::TerminalInference),
        question_kind: crate::seat::QuestionKind::parse(&fact.question_kind)
            .unwrap_or(crate::seat::QuestionKind::Information),
        native_request_id: fact.native_request_id.clone(),
        native_tool_use_id: fact.native_tool_use_id.clone(),
        native_payload: fact.native_payload.clone(),
        title: fact.title.clone(),
        text: fact.text.clone(),
        options: fact
            .options
            .iter()
            .map(|option| crate::seat::SeatOption {
                option_id: option.option_id.clone(),
                label: option.label.clone(),
                meaning: option.meaning.clone(),
                native_value: option.native_value.clone(),
            })
            .collect(),
        selected_option: fact.selected_option.clone(),
        confidence: crate::seat::Confidence {
            level: crate::seat::ConfidenceLevel::parse(&fact.confidence.level)
                .unwrap_or(crate::seat::ConfidenceLevel::Low),
            basis: fact.confidence.basis.clone(),
        },
        unknown: fact.unknown.clone(),
        observed_screen_revision: fact.observed_screen_revision,
        expires_at_ms: fact.expires_at_ms.map(i64::try_from).transpose()
            .context("seat expiry exceeds adapter timestamp range")?,
    })
}

/// Recompute the semantic question id one durable fact was observed under.
///
/// The reattached runtime needs the live map key, not just the durable id.
/// Terminal-inferred questions carry their identity in the content itself:
/// [`inferred_question_id`] hashes the seat identity plus the trimmed text
/// and option ids, so the same stored fact recomputes the exact id the
/// adapter assigned. Native-RPC and SDK-callback questions name their
/// remote request in `native_request_id`; each adapter keys its candidates
/// with a fixed prefix over that id. A fact that fits neither shape returns
/// `None` — it is adopted later by fingerprint match on re-observation,
/// never guessed.
fn semantic_question_id_for_fact(
    handle: &SeatHandle,
    fact: &SeatQuestionFact,
) -> Option<String> {
    match QuestionSourceKind::parse(&fact.source_kind) {
        Some(QuestionSourceKind::TerminalInference) => Some(inferred_question_id(
            handle,
            &fact.text,
            &fact
                .options
                .iter()
                .map(|option| SeatOption {
                    option_id: option.option_id.clone(),
                    label: option.label.clone(),
                    meaning: option.meaning.clone(),
                    native_value: option.native_value.clone(),
                })
                .collect::<Vec<_>>(),
        )),
        Some(QuestionSourceKind::NativeRpc) => fact
            .native_request_id
            .as_ref()
            .map(|id| format!("omp-ui:{id}")),
        Some(QuestionSourceKind::SdkCallback) => fact.native_request_id.as_ref().map(|id| {
            if fact.title.as_deref() == Some("AskUserQuestion") {
                format!("claude-ask:{id}")
            } else {
                format!("claude-perm:{id}")
            }
        }),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::seat::SeatAdapterId;

    fn handle() -> SeatHandle {
        SeatHandle {
            location_id: "%3".into(),
            adapter: SeatAdapterId::Tmux,
            adapter_version: "tmux-capture-v1".into(),
            host: "local".into(),
            cwd: Some("/project".into()),
            remote_session_id: None,
            current_command: Some("omp".into()),
            process_identity: None,
        }
    }

    fn fact(source_kind: &str) -> SeatQuestionFact {
        SeatQuestionFact {
            source_kind: source_kind.into(),
            question_kind: "planning".into(),
            native_request_id: None,
            native_tool_use_id: None,
            native_payload: None,
            title: None,
            text: "Continue?".into(),
            options: vec![SeatOptionFact {
                option_id: "yes".into(),
                label: "yes".into(),
                meaning: None,
                native_value: None,
            }],
            selected_option: None,
            confidence: SeatConfidenceFact {
                level: "medium".into(),
                basis: "observed".into(),
            },
            unknown: vec![],
            observed_screen_revision: 7,
            expires_at_ms: None,
            fingerprint: String::new(),
        }
    }

    /// This adapter is only a Store/error-boundary fixture. Its finite effect
    /// is a local append, not an OMP, tmux, SSH or model acceptance claim.
    struct LostReply {
        database: std::path::PathBuf,
        output: std::path::PathBuf,
        original_arm: Mutex<Option<SeatAnswerDecisionRecord>>,
    }

    #[async_trait::async_trait]
    impl SeatAdapter for LostReply {
        fn adapter_id(&self) -> SeatAdapterId { SeatAdapterId::Tmux }
        fn adapter_version(&self) -> &str { "lost-reply-fixture" }
        fn capability(&self) -> shenko_store::SeatCapability {
            shenko_store::SeatCapability {
                structured_questions: false, structured_answers: false, screen_observation: false,
                steer: false, interrupt: false, resume: false,
                notes: vec!["Store close-out fault fixture only".into()],
            }
        }
        async fn discover(&self) -> Result<Vec<SeatHandle>> { Ok(vec![handle()]) }
        async fn transport_live(&self, _seat: &SeatHandle) -> Result<bool> { Ok(true) }
        async fn observe(&self, seat: &SeatHandle) -> Result<SeatObservation> {
            Ok(SeatObservation {
                seat: seat.clone(), observation_revision: 1, observed_at: chrono::Utc::now(),
                screen: None, screen_text: String::new(),
                questions: vec![candidate_from_fact("original-question", &fact("terminal_inference"))?],
                unknown: Vec::new(), raw_evidence: b"controlled original question".to_vec(),
            })
        }
        async fn plan_effect(&self, _seat: &SeatHandle, question: &SeatQuestionCandidate,
            answer: &SeatAnswer) -> Result<Option<crate::seat::SeatEffectPlan>> {
            Ok(Some(crate::seat::SeatEffectPlan::new(crate::seat::AnswerTransport::TerminalInput,
                answer.text.as_deref().context("fixture answer text")?, "one original append")
                .with_question_key(question.question_id.clone())))
        }
        async fn preflight(&self, _seat: &SeatHandle, _question: &SeatQuestionCandidate,
            _plan: &crate::seat::SeatEffectPlan) -> Result<SeatPreflight> {
            Ok(SeatPreflight::Ready { detail: "controlled original question".into() })
        }
        async fn execute_effect(&self, _seat: &SeatHandle, plan: &crate::seat::SeatEffectPlan,
            fence: &SeatWriteFence) -> Result<SeatResponse> {
            use std::io::Write;
            let connection = rusqlite::Connection::open(&self.database)?;
            let raw: String = connection.query_row(
                "SELECT data FROM seat_answer_decisions WHERE question_id=?1 ORDER BY updated_commit_seq DESC LIMIT 1",
                [fence.question_id.to_string()], |row| row.get(0),
            )?;
            let armed: SeatAnswerDecisionRecord = serde_json::from_str(&raw)?;
            ensure!(armed.state == SeatAnswerDecisionState::Armed
                && armed.exact_effect_input_digest == plan.digest, "effect preceded the original arm");
            *self.original_arm.lock().await = Some(armed);
            let mut output = std::fs::OpenOptions::new().create(true).append(true).open(&self.output)?;
            output.write_all(plan.payload.as_bytes())?;
            output.sync_all()?;
            connection.execute_batch("CREATE TRIGGER reject_unknown_close
                BEFORE UPDATE ON seat_answer_decisions
                WHEN json_extract(NEW.data,'$.state')='answer_unknown'
                BEGIN SELECT RAISE(ABORT,'injected durable close failure'); END;")?;
            Err(anyhow::anyhow!("original transport reply was lost after append"))
        }
        async fn submit(&self, _seat: &SeatHandle, _text: &str, _fence: &SeatWriteFence)
            -> Result<SeatResponse> { Err(anyhow::anyhow!("fixture has no submit path")) }
        async fn interrupt(&self, _seat: &SeatHandle, _fence: &SeatWriteFence)
            -> Result<SeatResponse> { Err(anyhow::anyhow!("fixture has no interrupt path")) }
    }

    #[test]
    fn post_arm_transport_error_and_failed_close_keep_the_original_unknown_after_reopen() -> Result<()> {
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let dir = std::env::temp_dir().join(format!("shenko-seat-close-failure-{}", EntityId::new()));
            std::fs::create_dir_all(&dir)?;
            eprintln!("seat close-out evidence directory: {}", dir.display());
            let database = dir.join("store.db");
            let cas = dir.join("cas");
            let output = dir.join("original-effect.bin");
            let store = Arc::new(Store::open(database.clone(), cas.clone())?);
            let task = EntityId::new();
            let input = store.cas.seal_object(b"seat owner", "text/plain", "fixture", "raw", 1)?.object;
            let mut batch = shenko_types::store::WriteBatch::new();
            batch.task_upserts.push(shenko_types::task::TaskRecord::subject_root(task, EntityId::new(),
                input, CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO)));
            store.commit(batch)?;
            let seat = store.register_seat(EntityId::new(), task, "tmux", "lost-reply-fixture",
                SeatLocation::Tmux { host: "local".into(), session: "fixture".into(), window: 0,
                    pane: 0, pane_id: "%3".into(), cwd: "/project".into(), current_command: "omp".into(),
                    local_identity: None, remote_identity: None })?;
            let lease = store.acquire_seat_lease(shenko_store::SeatLeaseRequest {
                lease_id: EntityId::new(), seat_id: seat.seat_id, holder_task_id: task,
                lease_epoch: 1, fence_capability: "fixture-original-input".into(),
            })?;
            let adapter = Arc::new(LostReply { database: database.clone(), output: output.clone(),
                original_arm: Mutex::new(None) });
            let runtime = SeatRuntime::new(Arc::clone(&store));
            let attachment = SeatAttachment { task_id: task, seat_record_id: seat.seat_id,
                lease_id: lease.lease_id };
            runtime.attach(adapter.clone(), attachment).await?;
            let observation = runtime.observe("%3").await?;
            assert!(observation.unknown.is_empty());
            assert_eq!(observation.questions.len(), 1);
            let request = SeatRespondRequest {
                location_id: "%3".into(), semantic_question_id: "original-question".into(),
                answer: SeatAnswer { option_id: Some("yes".into()), text: Some("original answer\n".into()),
                    allow: None, reason: "controlled answer".into() },
                deciding_actor: "subject".into(), delegation_grant_ref: None,
                authority_revision: None, operation_id: EntityId::new(),
                expected_question_revision: None, expected_fingerprint: None,
                expected_seat_incarnation: None, expected_lease_epoch: None,
            };
            let result = runtime.respond(request.clone()).await?;
            assert_eq!(result.decision_state, SeatAnswerDecisionState::Armed);
            assert_eq!(result.question_state, SeatQuestionState::Responding);
            assert!(matches!(&result.response.confirmation, AnswerConfirmation::Unknown { reason }
                if reason.contains("original transport reply was lost after append")));
            assert!(result.refusal.as_deref().is_some_and(|reason|
                reason.contains("injected durable close failure")));
            let original = adapter.original_arm.lock().await.clone().context("original arm")?;
            assert_eq!(original.operation_id, Some(request.operation_id));
            assert_eq!(result.decision_id, original.decision_id);
            assert_eq!(result.effect_input_digest, original.exact_effect_input_digest);
            assert_eq!(serde_json::to_value(store.seat_answer_decision(original.decision_id)?)?,
                serde_json::to_value(Some(&original))?);
            assert!(!store.ledger.writer_is_open(), "storage failure keeps the original writer fenced");
            assert!(runtime.respond(request.clone()).await.is_err());
            assert_eq!(std::fs::read(&output)?, b"original answer\n");
            runtime.close().await?;
            drop(runtime);
            drop(store);
            let connection = rusqlite::Connection::open(&database)?;
            connection.execute_batch("DROP TRIGGER reject_unknown_close")?;
            drop(connection);
            let reopened = Arc::new(Store::open(database.clone(), cas)?);
            assert_eq!(serde_json::to_value(reopened.seat_answer_decision(original.decision_id)?)?,
                serde_json::to_value(Some(&original))?);
            let restarted = SeatRuntime::new(reopened);
            restarted.attach(adapter, attachment).await?;
            assert!(restarted.observe("%3").await?.unknown.is_empty());
            assert!(restarted.respond(request).await.is_err(), "an armed answer cannot be sent again");
            assert_eq!(std::fs::read(&output)?, b"original answer\n");
            restarted.close().await?;
            drop(restarted);
            std::fs::remove_dir_all(dir)?;
            Ok(())
        })
    }

    /// The reattach map key must be the same deterministic identity the
    /// adapter assigned live, so a restarted subject answers the very
    /// question that was recorded — never a fabricated duplicate.
    #[test]
    fn terminal_inference_facts_recompute_their_semantic_id() {
        let handle = handle();
        let fact = fact("terminal_inference");
        let semantic = semantic_question_id_for_fact(&handle, &fact).unwrap();
        let expected = inferred_question_id(
            &handle,
            "Continue?",
            &[SeatOption {
                option_id: "yes".into(),
                label: "yes".into(),
                meaning: None,
                native_value: None,
            }],
        );
        assert_eq!(semantic, expected);
    }

    /// Native request ids rebind under the adapter's own key prefix; a fact
    /// without a request id is adopted later by fingerprint, never guessed.
    #[test]
    fn native_facts_rebind_by_their_request_id() {
        let handle = handle();
        let mut native = fact("native_rpc");
        native.native_request_id = Some("req-9".into());
        assert_eq!(
            semantic_question_id_for_fact(&handle, &native).as_deref(),
            Some("omp-ui:req-9")
        );
        let mut callback = fact("sdk_callback");
        callback.native_request_id = Some("r2".into());
        assert_eq!(
            semantic_question_id_for_fact(&handle, &callback).as_deref(),
            Some("claude-perm:r2")
        );
        callback.title = Some("AskUserQuestion".into());
        assert_eq!(
            semantic_question_id_for_fact(&handle, &callback).as_deref(),
            Some("claude-ask:r2")
        );
        callback.native_request_id = None;
        assert_eq!(semantic_question_id_for_fact(&handle, &callback), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fleet_distinguishes_durable_attached_and_exited_seats_without_a_writer() {
        let dir = std::env::temp_dir().join(format!("shenko-fleet-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let task_id = EntityId::new();
        let record = store.register_seat(
            EntityId::new(), task_id, "omp_rpc", "omp-rpc-v1",
            SeatLocation::OmpRpc {
                host: "local".into(),
                remote_session_id: "private-command --secret=must-not-be-disclosed".into(),
            },
        ).unwrap();
        let other = store.register_seat(
            EntityId::new(), EntityId::new(), "omp_rpc", "omp-rpc-v1",
            SeatLocation::OmpRpc { host: "local".into(), remote_session_id: "other".into() },
        ).unwrap();
        let runtime = SeatRuntime::new(Arc::clone(&store));
        let (all, all_truncated) = runtime.fleet_view(None).await.unwrap();
        assert!(!all_truncated);
        assert_eq!(all.len(), 2);
        assert!(all.iter().any(|view| view.seat.task_id == other.task_id));
        let (durable, truncated) = runtime.fleet_view(Some(task_id)).await.unwrap();
        assert!(!truncated);
        assert_eq!(durable.len(), 1);
        assert_eq!(durable[0].seat.seat_id, record.seat_id);
        assert_ne!(durable[0].seat.seat_id, other.seat_id);
        assert_eq!(durable[0].transport_live, Some(false));
        assert!(durable[0].durable_only);
        assert_eq!(durable[0].seat.last_observed_at, None);
        assert!(
            durable[0].seat.capability.is_none(),
            "a durable-only seat has no adapter to declare a capability"
        );
        assert!(!serde_json::to_string(&durable).unwrap().contains("must-not-be-disclosed"));

        // A real owned child, not a protocol-readiness or model fixture.
        let adapter = Arc::new(crate::seat::omp_rpc::OmpRpcSeat::spawn(
            vec!["sh".into(), "-c".into(), "cat >/dev/null".into()], None,
        ).await.unwrap());
        runtime.attach(adapter.clone(), SeatAttachment {
            task_id, seat_record_id: record.seat_id, lease_id: EntityId::nil(),
        }).await.unwrap();
        let (attached, _) = runtime.fleet_view(Some(task_id)).await.unwrap();
        assert_eq!(attached[0].transport_live, Some(true));
        assert!(!attached[0].durable_only);
        assert!(attached[0].seat.last_observed_at.is_some());
        // Compare the complete native declaration, including unsupported
        // flags and notes, through the actual flattened fleet projection.
        let declared = adapter.capability();
        assert_eq!(attached[0].seat.capability.as_ref(), Some(&declared));
        let published = serde_json::to_value(&attached[0]).unwrap();
        assert_eq!(published["capability"], serde_json::to_value(&declared).unwrap());
        assert!(store.seat_current_lease(record.seat_id).unwrap().is_none());

        let closed = adapter.close().await;
        assert!(closed.is_ok(), "actual managed process teardown: {closed:?}");
        let (ended, _) = runtime.fleet_view(Some(task_id)).await.unwrap();
        assert_eq!(ended[0].transport_live, Some(false), "a retained handle is not a live process");
        assert!(ended[0].durable_only);
        assert_eq!(ended[0].seat.capability.as_ref(), Some(&declared),
            "adapter capability and transport liveness remain distinct facts");
        assert_eq!(store.seat(record.seat_id).unwrap().unwrap().record_revision, record.record_revision);
        assert!(store.seat_current_lease(record.seat_id).unwrap().is_none());
        let generation_closed = runtime.close().await;
        assert!(generation_closed.is_ok(), "seat generation teardown: {generation_closed:?}");
        let retained = runtime.attach(adapter.clone(), SeatAttachment {
            task_id, seat_record_id: record.seat_id, lease_id: EntityId::nil(),
        }).await;
        assert!(retained.is_err(), "closed generation accepted a retained adapter");
        drop(runtime);
        drop(adapter);
        drop(store);
        let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let restarted = SeatRuntime::new(reopened);
        let (view, _) = restarted.fleet_view(Some(task_id)).await.unwrap();
        assert_eq!(view[0].seat.seat_id, record.seat_id);
        assert!(view[0].durable_only);
        assert!(view[0].seat.capability.is_none(), "a reopened runtime has no adapter attached");
        assert_eq!(view[0].seat.last_observed_at, None, "no observation time is invented on reopen");
    }

    #[tokio::test]
    async fn respond_cas_fencing_and_read_only_relocation_refusal() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-seat-cas-fence-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let database = dir.join("store.db");
        let cas = dir.join("cas");
        let output = dir.join("never-written.bin");
        let store = Arc::new(Store::open(database.clone(), cas)?);
        let task = EntityId::new();
        let input = store.cas.seal_object(b"seat fence owner", "text/plain", "fixture", "raw", 1)?.object;
        let mut batch = shenko_types::store::WriteBatch::new();
        batch.task_upserts.push(shenko_types::task::TaskRecord::subject_root(
            task,
            EntityId::new(),
            input,
            CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO),
        ));
        store.commit(batch)?;

        let seat = store.register_seat(
            EntityId::new(),
            task,
            "tmux",
            "lost-reply-fixture",
            SeatLocation::Tmux {
                host: "local".into(),
                session: "fence".into(),
                window: 0,
                pane: 0,
                pane_id: "%3".into(),
                cwd: "/project".into(),
                current_command: "omp".into(),
                local_identity: None, remote_identity: None,
            },
        )?;
        let lease = store.acquire_seat_lease(shenko_store::SeatLeaseRequest {
            lease_id: EntityId::new(),
            seat_id: seat.seat_id,
            holder_task_id: task,
            lease_epoch: 2,
            fence_capability: "fixture-fence".into(),
        })?;
        let adapter = Arc::new(LostReply {
            database: database.clone(),
            output: output.clone(),
            original_arm: Mutex::new(None),
        });
        let runtime = SeatRuntime::new(Arc::clone(&store));
        runtime
            .attach(
                adapter,
                SeatAttachment {
                    task_id: task,
                    seat_record_id: seat.seat_id,
                    lease_id: lease.lease_id,
                },
            )
            .await?;
        let obs = runtime.observe("%3").await?;
        let bindings = runtime.observed_question_bindings("%3", &obs.questions).await?;
        assert_eq!(bindings.len(), 1);
        let binding = &bindings[0];

        let base_req = || SeatRespondRequest {
            location_id: "%3".into(),
            semantic_question_id: binding.semantic_question_id.clone(),
            answer: SeatAnswer {
                option_id: Some("yes".into()),
                text: Some("should-never-write\n".into()),
                allow: None,
                reason: "cas fence probe".into(),
            },
            deciding_actor: "subject".into(),
            delegation_grant_ref: None,
            authority_revision: None,
            operation_id: EntityId::new(),
            expected_question_revision: Some(binding.question_revision),
            expected_fingerprint: Some(binding.fingerprint.clone()),
            expected_seat_incarnation: Some(binding.seat_incarnation),
            expected_lease_epoch: Some(binding.lease_epoch),
        };

        // 1. Stale fingerprint refused BEFORE committing any decision or touching transport.
        let mut stale_fp = base_req();
        stale_fp.expected_fingerprint = Some("wrong-fingerprint".into());
        let err = runtime.respond(stale_fp).await.unwrap_err();
        assert!(format!("{err:#}").contains("stale_question"), "unexpected err: {err:#}");

        // 2. Stale question_revision refused by durable CAS.
        let mut stale_qrev = base_req();
        stale_qrev.expected_question_revision = Some(binding.question_revision + 1);
        assert!(runtime.respond(stale_qrev).await.is_err());

        // 3. Stale seat_incarnation refused by durable CAS.
        let mut stale_inc = base_req();
        stale_inc.expected_seat_incarnation = Some(binding.seat_incarnation + 1);
        assert!(runtime.respond(stale_inc).await.is_err());

        // 4. Stale lease_epoch refused by durable CAS.
        let mut stale_epoch = base_req();
        stale_epoch.expected_lease_epoch = Some(binding.lease_epoch + 1);
        assert!(runtime.respond(stale_epoch).await.is_err());

        // Zero bytes written to transport and question remains Open.
        assert!(!output.exists(), "stale fenced respond must never touch transport");
        assert_eq!(
            store.seat_question(binding.durable_question_id)?.map(|q| q.state),
            Some(SeatQuestionState::Open)
        );

        // 5. B6 / Decision 0011 §2: Store::relocate_seat refuses relocating an
        //    owner-bound read-only seat (`read_only_operation.is_some()`).
        let ro_seat = store.register_seat(
            EntityId::new(),
            task,
            "tmux",
            "tmux-capture-v1",
            SeatLocation::Tmux {
                host: "local".into(),
                session: "ro".into(),
                window: 0,
                pane: 0,
                pane_id: "%9".into(),
                cwd: "/project".into(),
                current_command: "claude".into(),
                local_identity: None, remote_identity: None,
            },
        )?;
        {
            let conn = rusqlite::Connection::open(&database)?;
            let raw: String = conn.query_row(
                "SELECT data FROM seat_records WHERE seat_id=?1",
                [ro_seat.seat_id.to_string()],
                |r| r.get(0),
            )?;
            let mut rec: shenko_store::SeatRecord = serde_json::from_str(&raw)?;
            rec.read_only_operation = Some(EntityId::new());
            conn.execute(
                "UPDATE seat_records SET data=?1 WHERE seat_id=?2",
                rusqlite::params![serde_json::to_string(&rec)?, ro_seat.seat_id.to_string()],
            )?;
        }
        let relocate_err = store
            .relocate_seat(
                ro_seat.seat_id,
                task,
                "tmux",
                "tmux-capture-v1",
                SeatLocation::Tmux {
                    host: "local".into(),
                    session: "ro".into(),
                    window: 0,
                    pane: 1,
                    pane_id: "%10".into(),
                    cwd: "/project".into(),
                    current_command: "claude".into(),
                    local_identity: None, remote_identity: None,
                },
            )
            .unwrap_err();
        assert!(
            format!("{relocate_err:#}").contains("seat_read_only_relocation_forbidden"),
            "read-only relocation must fail closed: {relocate_err:#}"
        );
        assert_eq!(
            store.seat(ro_seat.seat_id)?.map(|s| s.status),
            Some(SeatStatus::Active),
            "refused relocation must leave original read-only seat active"
        );

        runtime.close().await?;
        drop(runtime);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }
}
