//! Durable provider-quota state on the single mutation line.
//!
//! Every quota write — observation snapshot, forecast, policy, sealed
//! decision, admission/pacer state and attempt ledger rows — commits inside
//! the same IMMEDIATE ledger transaction it belongs to. A reservation and
//! its armed attempt rows therefore survive reopen, another worker cannot
//! replay a recorded admission into a second dispatch, and no second JSON
//! ledger exists next to the Store truth.
//!
//! `LocalAttempt.ledger_commit` is assigned by the ledger itself inside the
//! arming transaction, so a bound attempt is always identified by the exact
//! account/window/unit/request plus its real CommitRef. Armed or unknown
//! reservations stay charged until same-ledger provider coverage proves the
//! cost, or until a provider-announced fixed-period end that follows the
//! attempt's provider-terminal end proves it belongs to an earlier period;
//! no row is deleted for that. Only `NeverDispatched` evidence releases a
//! reservation, and the pacer rejects such evidence once an armed binding
//! exists.
use crate::store::{storage_error, Store};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use shenko_quota::{
    cancel, mark_armed, AdmissionOutcome, AttemptBilling, BackendState, DispatchEvidence, Choice,
    LocalAttempt, Pacer, PolicyDecision, QuotaAdmission, QuotaEvent, QuotaEventKind, QuotaForecast,
    QuotaPolicy, QuotaSnapshot, Range, SourceKind, WindowCost, WindowRef,
};
use shenko_types::commit::{CommitRef, CommitReceipt, UpdatedEntity};
use shenko_types::error::ShenkoError;
use shenko_types::ids::{EntityId, LedgerSeq, RecordRevision};
use std::collections::HashMap;
use std::num::NonZeroU32;

pub(crate) fn sealed_output_limit(conn: &Connection, value: &serde_json::Value) -> anyhow::Result<NonZeroU32> {
    #[derive(serde::Deserialize)]
    struct Selection {
        policy_id: EntityId,
        policy_revision: u64,
        policy_digest: shenko_types::object::Digest,
        decision_id: EntityId,
        profile_id: String,
        max_output_tokens: NonZeroU32,
    }
    let selection: Selection = serde::Deserialize::deserialize(value)?;
    let (decision, policy): (String, String) = conn.query_row(
        "SELECT d.data, p.data FROM quota_decisions d JOIN quota_policies p
         ON p.policy_id=d.policy_id AND p.revision=d.policy_revision WHERE d.decision_id=?1",
        [selection.decision_id.to_string()],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let decision: PolicyDecision = serde_json::from_str(&decision)?;
    let policy: QuotaPolicy = serde_json::from_str(&policy)?;
    anyhow::ensure!(selection.policy_id == policy.policy_id && selection.policy_revision == policy.revision
        && selection.decision_id == decision.decision_id && decision.policy_digest == selection.policy_digest
        && shenko_quota::policy_digest(&policy)? == selection.policy_digest,
        "sealed quota output does not identify the recorded policy and decision");
    let (Choice::Cloud { profile_id, .. } | Choice::Local { profile_id }) = &decision.choice else {
        anyhow::bail!("sealed quota output decision did not select a profile");
    };
    anyhow::ensure!(profile_id == &selection.profile_id && policy.profiles.iter().any(|profile|
        &profile.profile_id == profile_id && profile.max_output_tokens == Some(selection.max_output_tokens)),
        "sealed quota output differs from the recorded profile limit");
    Ok(selection.max_output_tokens)
}

pub(crate) fn subject_sealed_output_limit(store: &Store, conn: &Connection,
    step: &shenko_types::subject::SubjectStep) -> Result<Option<NonZeroU32>, ShenkoError>
{
    use shenko_types::object::Digest;
    let Some(object) = step.input_plan_ref.as_ref().filter(|object| matches!(object.codec.major, 16 | 18 | 20)) else {
        return Ok(None);
    };
    let bytes = store.cas.read_object(&object.digest)?;
    if bytes.len() as u64 != object.bytes || Digest::blake3(&bytes) != object.digest {
        return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
    }
    let input = crate::sealed_json::select_fields(&bytes, &[
        "schema_version", "step_id", "provider_selection/quota", "payload/max_tokens",
        "context/reserved_output_tokens",
    ])?;
    let check = || -> anyhow::Result<NonZeroU32> {
        use anyhow::Context as _;
        let limit = sealed_output_limit(conn, input.pointer("/provider_selection/quota")
            .context("schema-16 subject input lacks quota output authorization")?)?;
        let payload = input.pointer("/payload/max_tokens").and_then(serde_json::Value::as_u64);
        anyhow::ensure!(input["schema_version"].as_u64() == Some(u64::from(object.codec.major))
            && input["step_id"] == serde_json::to_value(step.step_id)?
            && payload == input.pointer("/context/reserved_output_tokens").and_then(serde_json::Value::as_u64)
            && payload.is_some_and(|tokens| tokens > 0 && tokens <= u64::from(limit.get())),
            "subject output authorization differs from the sealed payload or reservation");
        Ok(limit)
    };
    check().map(Some).map_err(|error| ShenkoError::conflict(error.to_string()))
}

/// Additive quota tables; history is never rewritten by a migration.
pub(crate) const QUOTA_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS quota_snapshots (
    snapshot_id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL,
    account_scope_ref TEXT NOT NULL,
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS quota_forecasts (
    forecast_id TEXT PRIMARY KEY,
    based_on_snapshot TEXT NOT NULL,
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS quota_policies (
    policy_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (policy_id, revision)
);
CREATE TABLE IF NOT EXISTS quota_decisions (
    decision_id TEXT PRIMARY KEY,
    policy_id TEXT NOT NULL,
    policy_revision INTEGER NOT NULL,
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS quota_pacer (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS quota_attempts (
    request_id TEXT NOT NULL,
    provider_id TEXT NOT NULL,
    account_scope_ref TEXT NOT NULL,
    window_key TEXT NOT NULL,
    commit_seq INTEGER NOT NULL,
    data TEXT NOT NULL,
    PRIMARY KEY (request_id, provider_id, account_scope_ref, window_key, commit_seq)
);
CREATE TABLE IF NOT EXISTS quota_sends (
    send_id TEXT PRIMARY KEY,
    request_id TEXT NOT NULL,
    send_seq INTEGER NOT NULL,
    claimed INTEGER NOT NULL DEFAULT 0,
    claimed_seq INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS quota_events (
    event_id TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL,
    account_scope_ref TEXT NOT NULL,
    kind TEXT NOT NULL,
    data TEXT NOT NULL,
    commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_quota_events_scope ON quota_events(account_scope_ref, commit_seq);
-- Every reader below asks for one scope's newest rows, or for the
-- stream after a position. Without these each read scanned and sorted the
-- whole append-only history, which only grows.
CREATE INDEX IF NOT EXISTS idx_quota_events_seq ON quota_events(commit_seq);
CREATE INDEX IF NOT EXISTS idx_quota_attempts_scope ON quota_attempts(provider_id, account_scope_ref, commit_seq);
CREATE INDEX IF NOT EXISTS idx_quota_snapshots_scope ON quota_snapshots(provider_id, account_scope_ref, commit_seq);
CREATE INDEX IF NOT EXISTS idx_quota_decisions_seq ON quota_decisions(commit_seq);
CREATE INDEX IF NOT EXISTS idx_quota_forecasts_seq ON quota_forecasts(commit_seq);
CREATE INDEX IF NOT EXISTS idx_quota_forecasts_scope ON quota_forecasts(
    json_extract(data,'$.provider_id'), json_extract(data,'$.account_scope_ref'), commit_seq);
"#;

/// Local period evidence, applied after `quota_attempts.ended_by_ns` exists.
/// Both are derived from recorded facts and stay on this node: replicated
/// attempts carry their end in the JSON only, and a replicated snapshot
/// announces no period end here. Missing evidence only keeps cost charged.
///
/// `quota_legacy_attempt_ends` is written once, by the first open that has
/// this table: every attempt row armed at or before `armed_through_seq`
/// predates live end recording, and `reconciled_seq` is set once
/// [`Store::reconcile_legacy_quota_attempt_ends`] has given those rows the
/// ends their durable provider-terminal evidence proves.
pub(crate) const QUOTA_PERIOD_SCHEMA: &str = r#"
CREATE INDEX IF NOT EXISTS idx_quota_attempts_window
    ON quota_attempts(provider_id, account_scope_ref, window_key, ended_by_ns);
CREATE TABLE IF NOT EXISTS quota_period_ends (
    provider_id TEXT NOT NULL,
    account_scope_ref TEXT NOT NULL,
    source_contract_ref TEXT NOT NULL,
    window_key TEXT NOT NULL,
    resets_at_ns INTEGER NOT NULL,
    PRIMARY KEY (provider_id, account_scope_ref, source_contract_ref, window_key, resets_at_ns)
);
CREATE TABLE IF NOT EXISTS quota_legacy_attempt_ends (
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    armed_through_seq INTEGER NOT NULL,
    reconciled_seq INTEGER
);
INSERT OR IGNORE INTO quota_legacy_attempt_ends(singleton, armed_through_seq)
    SELECT 1, COALESCE(MAX(seq), 0) FROM commit_log;
"#;

fn instant_ns(at: chrono::DateTime<chrono::Utc>) -> Result<i64, ShenkoError> {
    at.timestamp_nanos_opt().ok_or_else(|| conflict("quota instant is outside the representable range"))
}

/// The pacer write produced by `admit_quota_send`: the typed admission
/// outcome plus the ledger position of the durable record, when the call
/// actually changed state.
#[derive(Debug, Clone)]
pub struct QuotaAdmissionReceipt {
    pub outcome: AdmissionOutcome,
    pub commit: Option<CommitRef>,
}

fn conflict(reason: &str) -> ShenkoError {
    ShenkoError::conflict(reason)
}

fn read_pacer(conn: &Connection) -> Result<Pacer, ShenkoError> {
    let data: Option<String> = conn
        .query_row("SELECT data FROM quota_pacer WHERE singleton=1", [], |r| r.get(0))
        .optional()
        .map_err(storage_error)?;
    match data {
        Some(data) => Ok(serde_json::from_str(&data)?),
        None => Ok(Pacer::default()),
    }
}

fn write_pacer(
    tx: &Transaction<'_>,
    pacer: &Pacer,
    seq: LedgerSeq,
) -> Result<(), ShenkoError> {
    tx.execute(
        "INSERT INTO quota_pacer(singleton, data, commit_seq) VALUES(1,?1,?2)
         ON CONFLICT(singleton) DO UPDATE SET data=excluded.data, commit_seq=excluded.commit_seq",
        params![serde_json::to_string(pacer)?, seq.0 as i64],
    )
    .map_err(storage_error)?;
    Ok(())
}

/// Write one durable quota event inside the transaction that wrote the fact
/// it describes. The event and its cause therefore commit together: a
/// recorded observation always has its notification, and a notification
/// never exists without the fact.
fn insert_quota_event(
    tx: &Transaction<'_>,
    event: &QuotaEvent,
    seq: LedgerSeq,
) -> Result<(), ShenkoError> {
    let data = serde_json::to_string(event)?;
    tx.execute(
        "INSERT INTO quota_events(event_id,provider_id,account_scope_ref,kind,data,commit_seq)
         VALUES(?1,?2,?3,?4,?5,?6)",
        params![
            event.event_id.to_string(),
            event.provider_id,
            event.account_scope_ref,
            event.kind.as_str(),
            data,
            seq.0 as i64
        ],
    )
    .map_err(storage_error)?;
    Ok(())
}

/// The window keys of a snapshot whose period end moved forward since the
/// previous reading of the same source. A new period is an observed reset,
/// not a silently replaced balance.
fn reset_window_keys(previous: &QuotaSnapshot, current: &QuotaSnapshot) -> Vec<String> {
    let mut keys = Vec::new();
    for window in &current.windows {
        let Some(before) = previous.windows.iter().find(|old| old.window_key == window.window_key)
        else {
            continue;
        };
        let (Some(before_reset), Some(after_reset)) = (before.resets_at, window.resets_at) else {
            continue;
        };
        if after_reset > before_reset {
            keys.push(window.window_key.clone());
        }
    }
    keys
}

/// The profile a decision selects, if it selects one. A wait, an exhausted
/// provider or a blocked observation selects no model.
fn chosen_profile(choice: &Choice) -> Option<String> {
    match choice {
        Choice::Cloud { profile_id, .. } | Choice::Local { profile_id } => Some(profile_id.clone()),
        _ => None,
    }
}

/// The previous forecast of one account scope, ignoring one forecast id.
///
/// The forecast table stores the whole record, so the scope is resolved
/// from the record itself. The scan is bounded: only the newest rows can
/// be the previous forecast of the scope.
fn previous_scope_forecast(
    tx: &Transaction<'_>,
    provider_id: &str,
    account_scope_ref: &str,
    exclude: EntityId,
) -> Result<Option<QuotaForecast>, ShenkoError> {
    let mut stmt = tx
        .prepare(
            "SELECT data FROM quota_forecasts WHERE forecast_id<>?1 ORDER BY commit_seq DESC LIMIT 16",
        )
        .map_err(storage_error)?;
    let rows = stmt
        .query_map([exclude.to_string()], |r| r.get::<_, String>(0))
        .map_err(storage_error)?;
    for row in rows {
        let data = row.map_err(storage_error)?;
        let forecast: QuotaForecast = serde_json::from_str(&data)?;
        if forecast.provider_id == provider_id && forecast.account_scope_ref == account_scope_ref {
            return Ok(Some(forecast));
        }
    }
    Ok(None)
}

/// Whether any quota policy is recorded. With none, inference dispatch has no
/// quota gate at all and admissions are never required.
pub(crate) fn quota_gate_open(conn: &Connection) -> Result<bool, ShenkoError> {
    let count: i64 = conn
        .query_row("SELECT count(*) FROM quota_policies", [], |r| r.get(0))
        .map_err(storage_error)?;
    Ok(count > 0)
}

/// The sends of one sealed request in arming-commit order with each send's
/// claim commit seq (0 = unclaimed); a claimed send is the one an
/// AwaitingModel CAS durably bound, and claimed_seq orders dispatch
/// bindings across retries.
pub(crate) fn quota_request_sends(
    conn: &Connection,
    request_id: EntityId,
) -> Result<Vec<(EntityId, u64)>, ShenkoError> {
    let mut stmt = conn
        .prepare("SELECT send_id, claimed_seq FROM quota_sends WHERE request_id=?1 ORDER BY send_seq")
        .map_err(storage_error)?;
    let rows = stmt
        .query_map(
            [request_id.to_string()],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .map_err(storage_error)?;
    let mut sends = Vec::new();
    for row in rows {
        let (send, claimed_seq) = row.map_err(storage_error)?;
        let send_id = send.parse::<EntityId>().map_err(|_| {
            conflict("quota_sends row has a malformed send id")
        })?;
        sends.push((send_id, claimed_seq.max(0) as u64));
    }
    Ok(sends)
}

pub(crate) fn quota_send_claimable(
    tx: &Transaction<'_>, request_id: EntityId, send_id: EntityId, max_output_tokens: Option<NonZeroU32>,
) -> Result<bool, ShenkoError> {
    let sends = quota_request_sends(tx, request_id)?;
    let Some((_, claimed_seq)) = sends.iter().find(|(known, _)| *known == send_id) else {
        return Ok(false);
    };
    if *claimed_seq != 0 {
        return Ok(false);
    }
    let pacer = read_pacer(tx)?;
    Ok(pacer.reservation(&send_id).is_some_and(|reservation| {
        reservation.admission.state == shenko_quota::AdmissionState::Admitted
            && reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown)
            && reservation.admission.max_output_tokens == max_output_tokens
    }))
}

/// The dispatch claim inside every AwaitingModel step CAS: once quota is
/// configured, a request may be dispatched only through the exact send the
/// admitting gate selected. The claim verifies the send's lineage to this
/// immutable request, its admitted+armed+unclaimed state, and claims it in
/// the same transaction as the step CAS — never re-reading a mutable
/// "latest" — so a send published by another writer can neither hijack the
/// claim nor strand this send's budget. `claim_seq` stamps the durable
/// dispatch order for later evidence binding.
pub(crate) fn quota_claim_send(
    tx: &Transaction<'_>,
    request_id: EntityId,
    send_id: EntityId,
    claim_seq: LedgerSeq,
    max_output_tokens: Option<NonZeroU32>,
) -> Result<bool, ShenkoError> {
    if !quota_send_claimable(tx, request_id, send_id, max_output_tokens)? {
        return Ok(false);
    }
    Ok(tx
        .execute(
            "UPDATE quota_sends SET claimed=1, claimed_seq=?2 WHERE send_id=?1 AND claimed=0",
            params![send_id.to_string(), claim_seq.0 as i64],
        )
        .map_err(storage_error)?
        == 1)
}

impl Store {
    /// Record an observation snapshot. Re-recording the identical snapshot is
    /// idempotent; the same id with different bytes is a conflict.
    pub fn record_quota_snapshot(
        &self,
        snapshot: &QuotaSnapshot,
    ) -> Result<CommitReceipt, ShenkoError> {
        if snapshot.snapshot_id == EntityId::nil() {
            return Err(conflict("quota snapshot has no identity"));
        }
        self.ledger.with_mutation(
            || {
                let data = serde_json::to_string(snapshot)?;
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT data, commit_seq FROM quota_snapshots WHERE snapshot_id=?1",
                        [snapshot.snapshot_id.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if let Some((old, seq)) = existing {
                    if old == data {
                        tx.commit().map_err(storage_error)?;
                        return Ok(self.subject_receipt(
                            CommitRef::new(self.ledger.ledger_id(), LedgerSeq(seq as u64)),
                            vec![],
                        ));
                    }
                    return Err(conflict("quota snapshot id exists with different content"));
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "INSERT INTO quota_snapshots(snapshot_id,provider_id,account_scope_ref,data,commit_seq) VALUES(?1,?2,?3,?4,?5)",
                    params![snapshot.snapshot_id.to_string(), snapshot.provider_id,
                        snapshot.account_scope_ref, data, seq.0 as i64],
                )
                .map_err(storage_error)?;
                // The fixed-period ends this working provider reading
                // announces. A later reading of a following period may count
                // its own cost from one of them once it has passed.
                for (window_key, resets_at) in shenko_quota::announced_period_ends(snapshot) {
                    tx.execute(
                        "INSERT OR IGNORE INTO quota_period_ends(provider_id,account_scope_ref,source_contract_ref,window_key,resets_at_ns)
                         VALUES(?1,?2,?3,?4,?5)",
                        params![snapshot.provider_id, snapshot.account_scope_ref,
                            snapshot.source_contract_ref, window_key, instant_ns(resets_at)?],
                    )
                    .map_err(storage_error)?;
                }
                // The previous reading of the same source, used only to see
                // whether a window started a new period.
                let previous: Option<String> = tx
                    .query_row(
                        "SELECT data FROM quota_snapshots
                         WHERE provider_id=?1 AND account_scope_ref=?2 AND snapshot_id<>?3
                         ORDER BY commit_seq DESC LIMIT 1",
                        params![snapshot.provider_id, snapshot.account_scope_ref,
                            snapshot.snapshot_id.to_string()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                let observed = QuotaEvent::new(
                    snapshot.provider_id.clone(),
                    snapshot.account_scope_ref.clone(),
                    QuotaEventKind::Observed,
                    serde_json::json!({
                        "snapshot_id": snapshot.snapshot_id,
                        "source_kind": snapshot.source_kind,
                        "source_contract_ref": snapshot.source_contract_ref,
                        "source_version": snapshot.source_version,
                        "scope": snapshot.scope,
                        "attribution": snapshot.attribution,
                        "observation_status": snapshot.observation_status,
                        "observation_error": snapshot.observation_error,
                        "windows": snapshot.windows.iter().map(|window| serde_json::json!({
                            "window_key": window.window_key,
                            "scope": window.scope,
                            "metric": window.metric,
                            "unit": window.unit,
                            "kind": window.kind,
                            "enforcement": window.enforcement,
                            "remaining": window.remaining,
                            "used": window.used,
                            "capacity": window.capacity,
                            "resets_at": window.resets_at,
                            "replenishes_by": window.replenishes_by,
                            "inherits_from": window.inherits_from,
                        })).collect::<Vec<_>>(),
                        "absent_windows": snapshot.absent_windows,
                        "observed_at": snapshot.observed_at,
                    }),
                    snapshot.observed_at,
                );
                insert_quota_event(&tx, &observed, seq)?;
                if let Some(previous) = previous {
                    if let Ok(previous) = serde_json::from_str::<QuotaSnapshot>(&previous) {
                        let reset = reset_window_keys(&previous, snapshot);
                        if !reset.is_empty() {
                            let event = QuotaEvent::new(
                                snapshot.provider_id.clone(),
                                snapshot.account_scope_ref.clone(),
                                QuotaEventKind::ResetObserved,
                                serde_json::json!({
                                    "snapshot_id": snapshot.snapshot_id,
                                    "previous_snapshot_id": previous.snapshot_id,
                                    "windows": reset,
                                }),
                                snapshot.observed_at,
                            );
                            insert_quota_event(&tx, &event, seq)?;
                        }
                    }
                }
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(self.subject_receipt(
                    commit,
                    vec![UpdatedEntity {
                        entity_id: snapshot.snapshot_id,
                        record_revision: RecordRevision(0),
                    }],
                ))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Record a forecast; its source snapshot must already be recorded for
    /// the same provider/account so the provenance chain stays intact.
    pub fn record_quota_forecast(
        &self,
        forecast: &QuotaForecast,
    ) -> Result<CommitReceipt, ShenkoError> {
        if forecast.forecast_id == EntityId::nil() {
            return Err(conflict("quota forecast has no identity"));
        }
        self.ledger.with_mutation(
            || {
                let data = serde_json::to_string(forecast)?;
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let snapshot: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT provider_id, account_scope_ref, data FROM quota_snapshots WHERE snapshot_id=?1",
                        [forecast.based_on_snapshot.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                let Some((provider, scope, snapshot_data)) = snapshot else {
                    return Err(conflict("forecast source snapshot is not recorded"));
                };
                if provider != forecast.provider_id || scope != forecast.account_scope_ref {
                    return Err(conflict("forecast scope differs from its source snapshot"));
                }
                let stored: QuotaSnapshot = serde_json::from_str(&snapshot_data)?;
                if stored.snapshot_id != forecast.based_on_snapshot {
                    return Err(conflict("stored snapshot identity mismatch"));
                }
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT data, commit_seq FROM quota_forecasts WHERE forecast_id=?1",
                        [forecast.forecast_id.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if let Some((old, seq)) = existing {
                    if old == data {
                        tx.commit().map_err(storage_error)?;
                        return Ok(self.subject_receipt(
                            CommitRef::new(self.ledger.ledger_id(), LedgerSeq(seq as u64)),
                            vec![],
                        ));
                    }
                    return Err(conflict("quota forecast id exists with different content"));
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "INSERT INTO quota_forecasts(forecast_id,based_on_snapshot,data,commit_seq) VALUES(?1,?2,?3,?4)",
                    params![forecast.forecast_id.to_string(), forecast.based_on_snapshot.to_string(),
                        data, seq.0 as i64],
                )
                .map_err(storage_error)?;
                // A forecast whose planning view moved is a fact the subject
                // may act on. The comparison is against the previous
                // forecast of the same scope, so a recomputation of the same
                // numbers stays quiet.
                if let Some(previous) = previous_scope_forecast(
                    &tx,
                    &forecast.provider_id,
                    &forecast.account_scope_ref,
                    forecast.forecast_id,
                )? {
                    if shenko_quota::forecast_material(&previous)
                        != shenko_quota::forecast_material(forecast)
                    {
                        let event = QuotaEvent::new(
                            forecast.provider_id.clone(),
                            forecast.account_scope_ref.clone(),
                            QuotaEventKind::ForecastChanged,
                            serde_json::json!({
                                "forecast_id": forecast.forecast_id,
                                "previous_forecast_id": previous.forecast_id,
                                "based_on_snapshot": forecast.based_on_snapshot,
                                "freshness": forecast.freshness,
                                "source_validity": forecast.source_validity,
                                // Which replaceable forecast strategy produced
                                // the new plan. Absent on legacy
                                // records: unknown, never assumed.
                                "cost_model_version": forecast.cost_model_version.clone(),
                                // How far the plan reaches and how much it can
                                // be trusted.
                                "horizon": forecast.horizon,
                                "confidence": forecast.confidence,
                                "windows": forecast.windows.iter().map(|window| serde_json::json!({
                                    "window_key": window.window_key,
                                    "unit": window.unit,
                                    "basis": window.basis,
                                    "planning": window.planning,
                                    "remaining": window.remaining,
                                    "unreflected_own_cost": window.unreflected_own_cost,
                                })).collect::<Vec<_>>(),
                            }),
                            forecast.computed_at,
                        );
                        insert_quota_event(&tx, &event, seq)?;
                    }
                }
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(self.subject_receipt(
                    commit,
                    vec![UpdatedEntity {
                        entity_id: forecast.forecast_id,
                        record_revision: RecordRevision(0),
                    }],
                ))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Record one policy revision. The same revision with different content
    /// is rejected; `now` bounds the validation just like decision time.
    pub fn record_quota_policy(
        &self,
        policy: &QuotaPolicy,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<CommitReceipt, ShenkoError> {
        if policy.policy_id == EntityId::nil() || shenko_quota::policy_digest(policy).is_err()
            || shenko_quota::decide(policy, &[], &HashMap::<String, BackendState>::new(), None, now).is_err()
        {
            return Err(conflict("quota policy is invalid or unsupported"));
        }
        self.ledger.with_mutation(
            || {
                let data = serde_json::to_string(policy)?;
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT data, commit_seq FROM quota_policies WHERE policy_id=?1 AND revision=?2",
                        params![policy.policy_id.to_string(), policy.revision as i64],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if let Some((old, seq)) = existing {
                    if old == data {
                        tx.commit().map_err(storage_error)?;
                        return Ok(self.subject_receipt(
                            CommitRef::new(self.ledger.ledger_id(), LedgerSeq(seq as u64)),
                            vec![],
                        ));
                    }
                    return Err(conflict("quota policy revision exists with different content"));
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "INSERT INTO quota_policies(policy_id,revision,data,commit_seq) VALUES(?1,?2,?3,?4)",
                    params![policy.policy_id.to_string(), policy.revision as i64, data, seq.0 as i64],
                )
                .map_err(storage_error)?;
                // The policy belongs to the accounts its profiles charge, so
                // the event names the first scope it binds. A policy with
                // no cloud profile binds no account and names none.
                let (provider_id, account_scope_ref) = policy
                    .profiles
                    .iter()
                    .flat_map(|profile| profile.cost_per_request.iter())
                    .map(|cost| (cost.window.provider_id.clone(), cost.window.account_scope_ref.clone()))
                    .next()
                    .unwrap_or_default();
                let event = QuotaEvent::new(
                    provider_id,
                    account_scope_ref,
                    QuotaEventKind::PolicyChanged,
                    serde_json::json!({
                        "policy_id": policy.policy_id,
                        "revision": policy.revision,
                        "profiles": policy.profiles.iter()
                            .map(|profile| profile.profile_id.clone()).collect::<Vec<_>>(),
                    }),
                    now,
                );
                insert_quota_event(&tx, &event, seq)?;
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(self.subject_receipt(
                    commit,
                    vec![UpdatedEntity {
                        entity_id: policy.policy_id,
                        record_revision: RecordRevision(policy.revision),
                    }],
                ))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Record a sealed decision. Its policy revision must be the recorded
    /// policy row and every referenced forecast must be recorded.
    pub fn record_quota_decision(
        &self,
        decision: &PolicyDecision,
    ) -> Result<CommitReceipt, ShenkoError> {
        if decision.decision_id == EntityId::nil() {
            return Err(conflict("quota decision has no identity"));
        }
        self.ledger.with_mutation(
            || {
                let data = serde_json::to_string(decision)?;
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let policy_data: Option<String> = tx
                    .query_row(
                        "SELECT data FROM quota_policies WHERE policy_id=?1 AND revision=?2",
                        params![decision.policy_id.to_string(), decision.policy_revision as i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                let Some(policy_data) = policy_data else {
                    return Err(conflict("decision policy revision is not recorded"));
                };
                let policy: QuotaPolicy = serde_json::from_str(&policy_data)?;
                let digest = shenko_quota::policy_digest(&policy)
                    .map_err(|_| conflict("stored policy cannot be digested"))?;
                if digest != decision.policy_digest {
                    return Err(conflict("decision is not bound to the recorded policy"));
                }
                let mut heads = Vec::new();
                for forecast_id in &decision.based_on_forecasts {
                    let forecast_data: Option<String> = tx
                        .query_row(
                            "SELECT data FROM quota_forecasts WHERE forecast_id=?1",
                            [forecast_id.to_string()],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_error)?;
                    let Some(forecast_data) = forecast_data else {
                        return Err(conflict("decision cites an unrecorded forecast"));
                    };
                    let cited: QuotaForecast = serde_json::from_str(&forecast_data)?;
                    heads.push((cited.provider_id.clone(), cited.account_scope_ref.clone(),
                        cited.local_ledger_commit));
                    // The forecast chain must have been produced under this
                    // policy's own source admission: the base snapshot must
                    // be recorded, come from a source this policy admits,
                    // and be computed with that source's exact TTL and
                    // stale-use options. A forecast produced under another
                    // source's (or a guessed) lifetime can never authorize
                    // admission under this policy.
                    let snapshot_data: Option<String> = tx
                        .query_row(
                            "SELECT data FROM quota_snapshots WHERE snapshot_id=?1",
                            [cited.based_on_snapshot.to_string()],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_error)?;
                    let Some(snapshot_data) = snapshot_data else {
                        return Err(conflict("cited forecast has no recorded snapshot"));
                    };
                    let snapshot: QuotaSnapshot = serde_json::from_str(&snapshot_data)?;
                    // The cited forecast may only rest on a source this
                    // policy admits, under that source's own contract and
                    // with that source's exact lifetime options.
                    let admitted = policy.observation_sources.iter().any(|entry| {
                        entry.source_kind == snapshot.source_kind
                            && entry.admits_contract(&snapshot.source_contract_ref)
                            && entry.options() == cited.options
                    });
                    if !admitted {
                        return Err(conflict(
                            "decision relies on a source the policy does not admit under its own options",
                        ));
                    }
                }
                // A ledger head lets admission skip armed attempts the
                // forecast already counted, so only a cited forecast of the
                // same account can supply it.
                if decision.constraints.iter().any(|constraint| constraint.local_ledger_commit.is_some_and(|head|
                    !heads.iter().any(|(provider, scope, cited)| provider == &constraint.window.provider_id
                        && scope == &constraint.window.account_scope_ref && *cited == Some(head))))
                {
                    return Err(conflict("decision constraint names a ledger head no cited forecast recorded"));
                }
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT data, commit_seq FROM quota_decisions WHERE decision_id=?1",
                        [decision.decision_id.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if let Some((old, seq)) = existing {
                    if old == data {
                        tx.commit().map_err(storage_error)?;
                        return Ok(self.subject_receipt(
                            CommitRef::new(self.ledger.ledger_id(), LedgerSeq(seq as u64)),
                            vec![],
                        ));
                    }
                    return Err(conflict("quota decision id exists with different content"));
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "INSERT INTO quota_decisions(decision_id,policy_id,policy_revision,data,commit_seq) VALUES(?1,?2,?3,?4,?5)",
                    params![decision.decision_id.to_string(), decision.policy_id.to_string(),
                        decision.policy_revision as i64, data, seq.0 as i64],
                )
                .map_err(storage_error)?;
                // A change of the selected model is a fact the subject may
                // act on, but only when the route really changed: repeating
                // the same decision is not a new routing event.
                let previous: Option<String> = tx
                    .query_row(
                        "SELECT data FROM quota_decisions WHERE decision_id<>?1 ORDER BY commit_seq DESC LIMIT 1",
                        [decision.decision_id.to_string()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                let previous_profile = previous
                    .as_deref()
                    .map(serde_json::from_str::<PolicyDecision>)
                    .transpose()?
                    .and_then(|previous| chosen_profile(&previous.choice));
                let current_profile = chosen_profile(&decision.choice);
                if previous.is_some() && previous_profile != current_profile {
                    let (provider_id, account_scope_ref) = decision
                        .constraints
                        .first()
                        .map(|constraint| {
                            (
                                constraint.window.provider_id.clone(),
                                constraint.window.account_scope_ref.clone(),
                            )
                        })
                        .or_else(|| {
                            current_profile.as_ref().and_then(|profile_id| {
                                policy.profiles.iter().find(|profile| &profile.profile_id == profile_id)
                            })
                            .and_then(|profile| profile.cost_per_request.first())
                            .map(|cost| {
                                (
                                    cost.window.provider_id.clone(),
                                    cost.window.account_scope_ref.clone(),
                                )
                            })
                        })
                        .unwrap_or_default();
                    let event = QuotaEvent::new(
                        provider_id,
                        account_scope_ref,
                        QuotaEventKind::RoutingChanged,
                        serde_json::json!({
                            "decision_id": decision.decision_id,
                            "policy_id": decision.policy_id,
                            "policy_revision": decision.policy_revision,
                            "profile_id": current_profile,
                            "previous_profile_id": previous_profile,
                            "choice": decision.choice,
                            "decided_at": decision.decided_at,
                        }),
                        decision.decided_at,
                    );
                    insert_quota_event(&tx, &event, seq)?;
                }
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(self.subject_receipt(
                    commit,
                    vec![UpdatedEntity {
                        entity_id: decision.decision_id,
                        record_revision: RecordRevision(0),
                    }],
                ))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// The most recently recorded policy, if quota is configured at all.
    pub fn latest_quota_policy(&self) -> Result<Option<QuotaPolicy>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM quota_policies ORDER BY commit_seq DESC, revision DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        data.map(|data| serde_json::from_str(&data).map_err(ShenkoError::from)).transpose()
    }

    /// The most recently recorded decision together with the exact policy
    /// revision it was sealed against.
    pub fn latest_quota_decision(
        &self,
    ) -> Result<Option<(QuotaPolicy, PolicyDecision)>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row: Option<(String, String, i64)> = conn
            .query_row(
                "SELECT data, policy_id, policy_revision FROM quota_decisions ORDER BY commit_seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(storage_error)?;
        let Some((data, policy_id, revision)) = row else { return Ok(None) };
        let policy_data: Option<String> = conn
            .query_row(
                "SELECT data FROM quota_policies WHERE policy_id=?1 AND revision=?2",
                params![policy_id, revision],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let Some(policy_data) = policy_data else {
            return Err(conflict("recorded decision has no policy row"));
        };
        Ok(Some((serde_json::from_str(&policy_data)?, serde_json::from_str(&data)?)))
    }

    /// The most recently recorded snapshot for one provider/account scope
    /// produced by one observation source. Forecasts may only consume a
    /// snapshot through the policy's admission entry for that exact source.
    pub fn latest_quota_snapshot_for_source(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
        source: SourceKind,
    ) -> Result<Option<QuotaSnapshot>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT data FROM quota_snapshots WHERE provider_id=?1 AND account_scope_ref=?2 ORDER BY commit_seq DESC",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![provider_id, account_scope_ref], |r| r.get::<_, String>(0))
            .map_err(storage_error)?;
        for row in rows {
            let data = row.map_err(storage_error)?;
            let snapshot: QuotaSnapshot = serde_json::from_str(&data)?;
            if snapshot.source_kind == source {
                return Ok(Some(snapshot));
            }
        }
        Ok(None)
    }

    /// The most recently recorded snapshot of one exact source contract.
    ///
    /// One source kind can carry several contracts — a configured limit
    /// document and a usage report are both management API facts but not
    /// the same fact. A policy admits a contract, so the forecast chain
    /// must be able to pick exactly the reading that contract produced.
    pub fn latest_quota_snapshot_for_contract(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
        source: SourceKind,
        contract: &str,
    ) -> Result<Option<QuotaSnapshot>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT data FROM quota_snapshots WHERE provider_id=?1 AND account_scope_ref=?2 ORDER BY commit_seq DESC",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![provider_id, account_scope_ref], |r| r.get::<_, String>(0))
            .map_err(storage_error)?;
        for row in rows {
            let data = row.map_err(storage_error)?;
            let snapshot: QuotaSnapshot = serde_json::from_str(&data)?;
            if snapshot.source_kind == source && snapshot.source_contract_ref == contract {
                return Ok(Some(snapshot));
            }
        }
        Ok(None)
    }

    /// The most recently recorded snapshot of one provider/account scope,
    /// whatever source contract produced it.
    ///
    /// The subject-readable view needs the newest reading of an account,
    /// not a reading of one contract: the contracts are different facts
    /// about the same account and the view names the one it shows.
    pub fn latest_quota_snapshot(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
    ) -> Result<Option<QuotaSnapshot>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT data FROM quota_snapshots WHERE provider_id=?1 AND account_scope_ref=?2 ORDER BY commit_seq DESC LIMIT 1",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![provider_id, account_scope_ref], |r| r.get::<_, String>(0))
            .map_err(storage_error)?;
        for row in rows {
            let data = row.map_err(storage_error)?;
            let snapshot: QuotaSnapshot = serde_json::from_str(&data)?;
            return Ok(Some(snapshot));
        }
        Ok(None)
    }

    /// The most recently recorded forecast of one provider/account scope.
    ///
    /// The subject-readable view needs the plan its current decision was
    /// computed from, and that plan belongs to the account, not to one
    /// window. The scope lives inside the forecast body (the table predates
    /// per-scope columns), so the lookup reads it from the recorded JSON
    /// instead of adding a column or rewriting existing rows.
    pub fn latest_quota_forecast(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
    ) -> Result<Option<QuotaForecast>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM quota_forecasts
                 WHERE json_extract(data,'$.provider_id')=?1
                   AND json_extract(data,'$.account_scope_ref')=?2
                 ORDER BY commit_seq DESC LIMIT 1",
                params![provider_id, account_scope_ref],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let Some(data) = data else { return Ok(None) };
        let forecast: QuotaForecast = serde_json::from_str(&data)?;
        if forecast.provider_id != provider_id || forecast.account_scope_ref != account_scope_ref {
            return Err(conflict("recorded forecast scope differs from its stored columns"));
        }
        Ok(Some(forecast))
    }

    /// Measured useful work of one subject's admitted rounds, read from the
    /// ledger's own record (`expected_useful_work`).
    ///
    /// Rounds are the subject's own request attempts that reached terminal
    /// provider evidence; useful outcomes are the steps among them whose S1
    /// action durably committed. A step that was retried, rejected or never
    /// committed counts as a round that did not advance the subject — this is
    /// a measurement, never a score and never "one request equals one useful
    /// outcome". A subject with no terminal round has no evidence: `None`,
    /// not zero.
    pub fn quota_work_evidence(
        &self,
        agent_id: EntityId,
    ) -> Result<Option<shenko_quota::WorkEvidence>, ShenkoError> {
        // The ledger position the counts below are read at. Read first: the
        // connection guard must not be held across another lock.
        let head = self.current_commit_seq()?;
        let conn = self.ledger.conn.lock();
        let terminal_json = serde_json::to_string(&crate::SubjectRequestState::Terminal)
            .map_err(storage_error)?;
        let (rounds, useful): (i64, i64) = conn
            .query_row(
                "SELECT COUNT(*),
                        COUNT(DISTINCT CASE
                            WHEN json_extract(steps.data,'$.commit_ref') IS NOT NULL
                            THEN attempts.step_id
                        END)
                 FROM subject_request_attempts AS attempts
                 LEFT JOIN subject_steps AS steps ON steps.step_id=attempts.step_id
                 WHERE attempts.agent_id=?1 AND attempts.state IN ('terminal', ?2)",
                rusqlite::params![agent_id.to_string(), terminal_json],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(storage_error)?;
        if rounds <= 0 {
            return Ok(None);
        }
        if useful < 0 || useful > rounds {
            // A committed step per terminal round can never exceed one; a
            // larger count means the durable rows contradict the unit, and
            // the honest answer is that this cannot be measured.
            return Ok(None);
        }
        Ok(Some(shenko_quota::WorkEvidence {
            unit: shenko_quota::WorkUnit::CommittedSubjectStep,
            rounds_observed: rounds as u64,
            useful_observed: useful as u64,
            evidence: CommitRef::new(self.ledger.ledger_id(), LedgerSeq(head)),
        }))
    }

    /// Record one durable quota event. Re-recording the
    /// identical event is idempotent; the same id with different bytes is a
    /// conflict.
    pub fn record_quota_event(&self, event: &QuotaEvent) -> Result<CommitReceipt, ShenkoError> {
        if event.event_id == EntityId::nil() {
            return Err(conflict("quota event has no identity"));
        }
        self.ledger.with_mutation(
            || {
                let data = serde_json::to_string(event)?;
                let event_id = event.event_id.to_string();
                let provider_id = event.provider_id.clone();
                let account_scope_ref = event.account_scope_ref.clone();
                let kind = event.kind.as_str();
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let existing: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT data, commit_seq FROM quota_events WHERE event_id=?1",
                        [&event_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if let Some((old, seq)) = existing {
                    if old == data {
                        tx.commit().map_err(storage_error)?;
                        return Ok(self.subject_receipt(
                            CommitRef::new(self.ledger.ledger_id(), LedgerSeq(seq as u64)),
                            vec![],
                        ));
                    }
                    return Err(conflict("quota event id exists with different content"));
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute(
                    "INSERT INTO quota_events(event_id,provider_id,account_scope_ref,kind,data,commit_seq)
                     VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        event_id,
                        provider_id,
                        account_scope_ref,
                        kind,
                        data,
                        seq.0 as i64
                    ],
                )
                .map_err(storage_error)?;
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(self.subject_receipt(
                    commit,
                    vec![UpdatedEntity {
                        entity_id: event.event_id,
                        record_revision: RecordRevision(0),
                    }],
                ))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Durable quota events after a commit position, oldest first, each with
    /// the commit position it was written at. This is the subject-readable
    /// stream of quota facts.
    pub fn quota_events_since(
        &self,
        after_commit_seq: u64,
        limit: usize,
    ) -> Result<Vec<(u64, QuotaEvent)>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT commit_seq, data FROM quota_events WHERE commit_seq > ?1 ORDER BY commit_seq LIMIT ?2",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![after_commit_seq as i64, limit as i64], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(storage_error)?;
        let mut events = Vec::new();
        for row in rows {
            let (seq, data) = row.map_err(storage_error)?;
            events.push((seq.max(0) as u64, serde_json::from_str(&data)?));
        }
        Ok(events)
    }

    /// The commit position of the newest quota event, or zero when there is
    /// none. A reader that starts here sees the facts that happen next, not
    /// a replay of the whole history.
    pub fn latest_quota_event_seq(&self) -> Result<u64, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let seq: Option<i64> = conn
            .query_row("SELECT max(commit_seq) FROM quota_events", [], |r| r.get(0))
            .map_err(storage_error)?;
        Ok(seq.unwrap_or(0).max(0) as u64)
    }

    /// The most recent event of one kind for one provider/account scope.
    /// It is the comparison point for merging repeated notifications.
    pub fn latest_quota_event(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
        kind: QuotaEventKind,
    ) -> Result<Option<QuotaEvent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM quota_events WHERE provider_id=?1 AND account_scope_ref=?2 AND kind=?3
                 ORDER BY commit_seq DESC LIMIT 1",
                params![provider_id, account_scope_ref, kind.as_str()],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        data.map(|data| serde_json::from_str(&data).map_err(ShenkoError::from)).transpose()
    }

    /// Sends recorded for one sealed request in arming-commit order with
    /// each send's claim commit seq (0 = unclaimed). A claimed send has a
    /// committed AwaitingModel binding; the largest claim seq is the most
    /// recently authorized dispatch.
    pub fn quota_send_ids(
        &self,
        request_id: EntityId,
    ) -> Result<Vec<(EntityId, u64)>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        quota_request_sends(&conn, request_id)
    }

    /// Whether any attempt was ever recorded in one provider/account scope.
    pub fn has_quota_attempts(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
    ) -> Result<bool, ShenkoError> {
        let conn = self.ledger.conn.lock();
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM quota_attempts WHERE provider_id=?1 AND account_scope_ref=?2)",
            params![provider_id, account_scope_ref],
            |r| r.get(0),
        )
        .map_err(storage_error)
    }

    /// The ledger facts one forecast of `snapshot` is computed from, read in
    /// one consistent read: per window, the latest announced period end of
    /// the same source contract that had passed (by `clock_uncertainty`) at
    /// the reading, the attempts that may still charge the window, and the
    /// local ledger head they were read at.
    ///
    /// Only attempts whose recorded provider-terminal end lies before the
    /// window's floor are left out; the forecast applies the same rule to
    /// everything returned, so this read only narrows, never decides.
    /// The first call on a ledger first runs
    /// [`Self::reconcile_legacy_quota_attempt_ends`].
    pub fn quota_forecast_inputs(
        &self,
        snapshot: &QuotaSnapshot,
        clock_uncertainty: chrono::Duration,
    ) -> Result<shenko_quota::ForecastInputs, ShenkoError> {
        if clock_uncertainty < chrono::Duration::zero() {
            return Err(conflict("quota clock uncertainty is negative"));
        }
        let passed = snapshot.observed_at.checked_sub_signed(clock_uncertainty)
            .ok_or_else(|| conflict("quota reading time minus clock uncertainty is out of range"))?;
        let passed_ns = instant_ns(passed)?;
        // Attempts armed before ends were recorded get theirs from durable
        // evidence first; once done this is one row read.
        self.reconcile_legacy_quota_attempt_ends()?;
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction().map_err(storage_error)?;
        let head: i64 = tx
            .query_row("SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |r| r.get(0))
            .map_err(storage_error)?;
        let head = u64::try_from(head).map_err(|error| ShenkoError::storage(error.to_string()))?;
        let mut inputs = shenko_quota::ForecastInputs {
            attempts: Vec::new(),
            period_floors: HashMap::new(),
            local_ledger_commit: Some(CommitRef::new(self.ledger.ledger_id(), LedgerSeq(head))),
        };
        let mut keys = std::collections::BTreeSet::new();
        for window in &snapshot.windows {
            if !keys.insert(window.window_key.as_str()) {
                continue;
            }
            let floor = match window.resets_at {
                Some(ends) if shenko_quota::period_floor_applies(snapshot, window) => {
                    let floor: Option<i64> = tx
                        .query_row(
                            "SELECT max(resets_at_ns) FROM quota_period_ends
                             WHERE provider_id=?1 AND account_scope_ref=?2 AND source_contract_ref=?3
                               AND window_key=?4 AND resets_at_ns<=?5 AND resets_at_ns<?6",
                            params![snapshot.provider_id, snapshot.account_scope_ref,
                                snapshot.source_contract_ref, window.window_key, passed_ns, instant_ns(ends)?],
                            |r| r.get(0),
                        )
                        .map_err(storage_error)?;
                    floor.map(chrono::DateTime::from_timestamp_nanos)
                }
                _ => None,
            };
            // An attempt ended at or before this instant is billed before the
            // floor; every other attempt, and every attempt without a
            // recorded end here, is read.
            let before_floor = floor
                .map(|floor| floor.checked_sub_signed(clock_uncertainty)
                    .and_then(|at| at.checked_sub_signed(shenko_quota::PERIOD_END_RESOLUTION))
                    .ok_or_else(|| conflict("quota period floor is out of range"))
                    .and_then(instant_ns))
                .transpose()?;
            let mut stmt = tx
                .prepare_cached(
                    "SELECT data FROM quota_attempts
                     WHERE provider_id=?1 AND account_scope_ref=?2 AND window_key=?3
                       AND (?4 IS NULL OR ended_by_ns IS NULL OR ended_by_ns>?4)
                     ORDER BY commit_seq",
                )
                .map_err(storage_error)?;
            let rows = stmt
                .query_map(
                    params![snapshot.provider_id, snapshot.account_scope_ref, window.window_key, before_floor],
                    |r| r.get::<_, String>(0),
                )
                .map_err(storage_error)?;
            for row in rows {
                inputs.attempts.push(serde_json::from_str(&row.map_err(storage_error)?)?);
            }
            if let Some(floor) = floor {
                inputs.period_floors.insert(window.window_key.clone(), floor);
            }
        }
        drop(tx);
        Ok(inputs)
    }

    /// Every recorded attempt in one provider/account scope, commit order:
    /// the complete history, for inspection and reconciliation. Forecasts
    /// read [`Self::quota_forecast_inputs`] instead.
    pub fn quota_attempts(
        &self,
        provider_id: &str,
        account_scope_ref: &str,
    ) -> Result<Vec<LocalAttempt>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT data FROM quota_attempts WHERE provider_id=?1 AND account_scope_ref=?2 ORDER BY commit_seq",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![provider_id, account_scope_ref], |r| r.get::<_, String>(0))
            .map_err(storage_error)?;
        let mut attempts = Vec::new();
        for row in rows {
            let attempt: LocalAttempt = serde_json::from_str(&row.map_err(storage_error)?)?;
            attempts.push(attempt);
        }
        Ok(attempts)
    }

    /// The current durable pacer; an empty ledger has an empty pacer.
    pub fn quota_pacer(&self) -> Result<Pacer, ShenkoError> {
        let conn = self.ledger.conn.lock();
        read_pacer(&conn)
    }

    /// Admission of one wire SEND under the built-in cadence baseline.
    ///
    /// A runtime that installed a cadence strategy uses
    /// [`Self::admit_quota_send_with`]; this entry point is exactly the
    /// zero-plugin configuration and therefore keeps the pre-existing
    /// behavior byte for byte.
    pub fn admit_quota_send(
        &self,
        request_id: EntityId,
        policy: &QuotaPolicy,
        decision: &PolicyDecision,
        send_id: EntityId,
        availability: &HashMap<String, BackendState>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<QuotaAdmissionReceipt, ShenkoError> {
        self.admit_quota_send_with(
            &shenko_quota::QuotaStrategies::baseline(),
            request_id,
            policy,
            decision,
            send_id,
            availability,
            now,
        )
    }

    /// Run typed admission for one wire SEND `send_id` of the immutable
    /// sealed `request_id` and persist any pacer change plus the send's
    /// lineage row in the same mutation, so a charged send can never become
    /// unfindable. An existing lineage row must bind the identical request;
    /// the policy and decision must be the recorded rows verbatim.
    ///
    /// `strategies` supplies the replaceable admission cadence
    /// The cadence is consulted inside this same transaction and may
    /// only withhold a fresh admission: the pacer, the preserved armed
    /// history and every refusal stay the library's own transition, so a
    /// strategy cannot grant budget the portfolio does not have. A refusing
    /// strategy aborts the transaction with nothing written.
    pub fn admit_quota_send_with(
        &self,
        strategies: &shenko_quota::QuotaStrategies,
        request_id: EntityId,
        policy: &QuotaPolicy,
        decision: &PolicyDecision,
        send_id: EntityId,
        availability: &HashMap<String, BackendState>,
        now: chrono::DateTime<chrono::Utc>,
    ) -> Result<QuotaAdmissionReceipt, ShenkoError> {
        let policy_data = serde_json::to_string(policy)?;
        let decision_data = serde_json::to_string(decision)?;
        let request_row = request_id.to_string();
        let send_row = send_id.to_string();
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let stored_policy: Option<String> = tx
                    .query_row(
                        "SELECT data FROM quota_policies WHERE policy_id=?1 AND revision=?2",
                        params![policy.policy_id.to_string(), policy.revision as i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if stored_policy.as_deref() != Some(policy_data.as_str()) {
                    return Err(conflict("admission policy is not the recorded policy"));
                }
                let stored_decision: Option<String> = tx
                    .query_row(
                        "SELECT data FROM quota_decisions WHERE decision_id=?1",
                        [decision.decision_id.to_string()],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                if stored_decision.as_deref() != Some(decision_data.as_str()) {
                    return Err(conflict("admission decision is not the recorded decision"));
                }
                if decision.policy_id != policy.policy_id
                    || decision.policy_revision != policy.revision
                {
                    return Err(conflict("decision does not belong to this policy"));
                }
                let mut pacer = read_pacer(&tx)?;
                let before = pacer.clone();
                let outcome = shenko_quota::admit_with_cadence(
                    policy,
                    decision,
                    send_id,
                    &mut pacer,
                    availability,
                    now,
                    strategies.cadence(),
                )
                .map_err(|error| conflict(&format!("quota cadence strategy refused: {error}")))?;
                let mut commit = None;
                if pacer != before {
                    let seq = self.ledger.allocate_seq(&tx)?;
                    // The send→request lineage is born with the reservation
                    // it charges; a later arming commit verifies, never
                    // invents, this association.
                    let lineage: Option<String> = tx
                        .query_row(
                            "SELECT request_id FROM quota_sends WHERE send_id=?1",
                            [&send_row],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_error)?;
                    match lineage {
                        Some(bound) if bound == request_row => {}
                        Some(_) => {
                            return Err(conflict("send id is bound to another request"))
                        }
                        None => {
                            tx.execute(
                                "INSERT INTO quota_sends(send_id,request_id,send_seq,claimed) VALUES(?1,?2,?3,0)",
                                params![send_row, request_row, seq.0 as i64],
                            )
                            .map_err(storage_error)?;
                        }
                    }
                    write_pacer(&tx, &pacer, seq)?;
                    // A constraint that stops a request is a fact the
                    // subject may act on. The same constraint repeated for
                    // the same scope is not a new event.
                    let constraint_state = match &outcome {
                        AdmissionOutcome::Quota(admission)
                        | AdmissionOutcome::Existing { admission } => match admission.state {
                            shenko_quota::AdmissionState::QuotaPolicyWait => Some("quota_policy_wait"),
                            shenko_quota::AdmissionState::ProviderExhausted => Some("provider_exhausted"),
                            shenko_quota::AdmissionState::ObservationBlocked => Some("observation_blocked"),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(state) = constraint_state {
                        let (provider_id, account_scope_ref) = decision
                            .constraints
                            .first()
                            .map(|constraint| {
                                (
                                    constraint.window.provider_id.clone(),
                                    constraint.window.account_scope_ref.clone(),
                                )
                            })
                            .unwrap_or_default();
                        let previous: Option<String> = tx
                            .query_row(
                                "SELECT data FROM quota_events
                                 WHERE provider_id=?1 AND account_scope_ref=?2 AND kind=?3
                                 ORDER BY commit_seq DESC LIMIT 1",
                                params![provider_id, account_scope_ref,
                                    QuotaEventKind::ConstraintReached.as_str()],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(storage_error)?;
                        let repeated = previous
                            .and_then(|data| serde_json::from_str::<QuotaEvent>(&data).ok())
                            .and_then(|event| {
                                event.payload.get("state").and_then(|value| value.as_str()).map(str::to_owned)
                            })
                            .is_some_and(|last| last == state);
                        if !repeated {
                            let reason = match &outcome {
                                AdmissionOutcome::Quota(admission)
                                | AdmissionOutcome::Existing { admission } => admission.reason.clone(),
                                _ => String::new(),
                            };
                            let event = QuotaEvent::new(
                                provider_id,
                                account_scope_ref,
                                QuotaEventKind::ConstraintReached,
                                serde_json::json!({
                                    "state": state,
                                    "request_id": request_id,
                                    "decision_id": decision.decision_id,
                                    "reason": reason,
                                }),
                                now,
                            );
                            insert_quota_event(&tx, &event, seq)?;
                        }
                    }
                    let commit_ref = CommitRef::new(self.ledger.ledger_id(), seq);
                    self.record_subject_commit(&tx, commit_ref, 1)?;
                    commit = Some(commit_ref);
                } else if pacer.reservation(&send_id).is_some() {
                    // Idempotent replays still prove the existing send's
                    // lineage: a send bound to another request must never
                    // report an existing admission for THIS request.
                    let lineage: Option<String> = tx
                        .query_row(
                            "SELECT request_id FROM quota_sends WHERE send_id=?1",
                            [&send_row],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_error)?;
                    match lineage.as_deref() {
                        Some(bound) if bound == request_row => {}
                        Some(_) => {
                            return Err(conflict("send id is bound to another request"))
                        }
                        None => {
                            return Err(conflict(
                                "charged send has no lineage; reconcile before admitting",
                            ))
                        }
                    }
                }
                tx.commit().map_err(storage_error)?;
                Ok(QuotaAdmissionReceipt { outcome, commit })
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Persist the armed binding for one wire SEND of `request_id` BEFORE
    /// its dispatch: one ledger attempt row per quota window plus the
    /// send→request lineage row, all in this same commit. The immutable
    /// sealed request id is preserved; each retry wires a fresh admission
    /// identity through a new `send_id` recorded here. Replaying an
    /// already-armed send verifies its original rows and lineage instead
    /// of creating parallel attempts; the caller must pass the armed
    /// admission record (from `quota_pacer`), since the pre-arm revision
    /// can never prove its own arming.
    pub fn arm_quota_send(
        &self,
        request_id: EntityId,
        admission: &QuotaAdmission,
    ) -> Result<(QuotaAdmission, CommitRef), ShenkoError> {
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                let mut pacer = read_pacer(&tx)?;
                let bound_attempts = match pacer.reservation(&admission.request_id) {
                    Some(reservation)
                        if reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown)
                            && reservation.admission == *admission =>
                    {
                        Some(reservation.attempts.clone())
                    }
                    _ => None,
                };
                let armed = if let Some(bound_attempts) = bound_attempts {
                    // Armed already: the first commits are the truth. They
                    // must still exist; a missing row is ledger damage,
                    // never silently re-armed under a different commit.
                    for bound in &bound_attempts {
                        if bound.ledger_commit.ledger_id != self.ledger.ledger_id() {
                            return Err(conflict(
                                "armed attempt is bound to another ledger",
                            ));
                        }
                        let present: Option<i64> = tx
                            .query_row(
                                "SELECT 1 FROM quota_attempts WHERE request_id=?1 AND provider_id=?2 AND account_scope_ref=?3 AND window_key=?4 AND commit_seq=?5",
                                params![admission.request_id.to_string(),
                                    bound.window.provider_id, bound.window.account_scope_ref,
                                    bound.window.window_key, bound.ledger_commit.seq.0 as i64],
                                |r| r.get(0),
                            )
                            .optional()
                            .map_err(storage_error)?;
                        if present.is_none() {
                            return Err(conflict("armed attempt row is missing"));
                        }
                    }
                    // The send→request lineage must also match verbatim.
                    let lineage: Option<String> = tx
                        .query_row(
                            "SELECT request_id FROM quota_sends WHERE send_id=?1",
                            [admission.request_id.to_string()],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_error)?;
                    if lineage.as_deref() != Some(request_id.to_string().as_str()) {
                        return Err(conflict("armed send lineage is missing or bound elsewhere"));
                    }
                    admission.clone()
                } else {
                    // The lineage was written by the admission commit; an
                    // armed send that its own admit did not bind is ledger
                    // damage, never silently re-anchored.
                    let lineage: Option<String> = tx
                        .query_row(
                            "SELECT request_id FROM quota_sends WHERE send_id=?1",
                            [admission.request_id.to_string()],
                            |r| r.get(0),
                        )
                        .optional()
                        .map_err(storage_error)?;
                    if lineage.as_deref() != Some(request_id.to_string().as_str()) {
                        return Err(conflict("armed send lineage is missing or bound elsewhere"));
                    }
                    let attempts: Vec<LocalAttempt> = admission
                        .estimated_cost
                        .iter()
                        .map(|cost| LocalAttempt {
                            request_id: admission.request_id,
                            provider_id: cost.window.provider_id.clone(),
                            account_scope_ref: cost.window.account_scope_ref.clone(),
                            window_key: cost.window.window_key.clone(),
                            unit: cost.unit.clone(),
                            ledger_commit: commit,
                            cost: cost.amount,
                            billing: AttemptBilling::Unknown,
                            ended: None,
                        })
                        .collect();
                    let armed = mark_armed(&mut pacer, admission, &attempts)
                        .map_err(|error| {
                            conflict(&format!("quota arm rejected: {error}"))
                        })?;
                    for attempt in &attempts {
                        tx.execute(
                            "INSERT INTO quota_attempts(request_id,provider_id,account_scope_ref,window_key,commit_seq,data) VALUES(?1,?2,?3,?4,?5,?6)",
                            params![attempt.request_id.to_string(), attempt.provider_id,
                                attempt.account_scope_ref, attempt.window_key,
                                commit.seq.0 as i64, serde_json::to_string(attempt)?],
                        )
                        .map_err(storage_error)?;
                    }
                    write_pacer(&tx, &pacer, seq)?;
                    armed
                };
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok((armed, commit))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Cancel a reservation. A never-dispatched request releases its window
    /// budgets; an armed or unknown request keeps the conservative charge
    /// until same-ledger coverage proves the cost.
    pub fn cancel_quota_admission(
        &self,
        admission: &QuotaAdmission,
        evidence: DispatchEvidence,
    ) -> Result<(QuotaAdmission, Vec<WindowCost>, CommitRef), ShenkoError> {
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let mut pacer = read_pacer(&tx)?;
                let (cancelled, retained) = cancel(&mut pacer, admission, evidence)
                    .map_err(|error| conflict(&format!("quota cancel rejected: {error}")))?;
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                if evidence == DispatchEvidence::NeverDispatched {
                    tx.execute(
                        "DELETE FROM quota_attempts WHERE request_id=?1",
                        [admission.request_id.to_string()],
                    )
                    .map_err(storage_error)?;
                }
                write_pacer(&tx, &pacer, seq)?;
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok((cancelled, retained, commit))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Release an armed send whose request ended before it reached the
    /// provider. The proof is the request's own recorded terminal; without
    /// it the send keeps its charge. Returns whether a charge was released.
    pub fn release_unsent_quota_send(
        &self,
        request_id: EntityId,
        send_id: EntityId,
    ) -> Result<bool, ShenkoError> {
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let unsent = self.read_subject_request_tx(&tx, request_id)?.is_some_and(|attempt|
                    attempt.send_id == Some(send_id)
                        && attempt.latest_terminal().is_some_and(|terminal|
                            terminal.outcome.pointer("/termination/kind").and_then(serde_json::Value::as_str)
                                == Some("never_dispatched")));
                if !unsent {
                    return Err(conflict("quota send has no evidence that it was never dispatched"));
                }
                let mut pacer = read_pacer(&tx)?;
                if !shenko_quota::admission::release_unsent(&mut pacer, send_id)
                    .map_err(|error| conflict(&format!("quota release rejected: {error}")))?
                {
                    return Ok(false);
                }
                let seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                tx.execute("DELETE FROM quota_attempts WHERE request_id=?1", [send_id.to_string()])
                    .map_err(storage_error)?;
                write_pacer(&tx, &pacer, seq)?;
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(true)
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Record provider-terminal evidence for every armed attempt row of one
    /// wire send in one transaction: each row gets its end `{ended_by, commit}`
    /// and, for a window in `measured`, the provider-reported cost with
    /// billing `Settled`. Windows that cannot be measured keep billing
    /// unknown but still get their end. The first recorded end is final: a
    /// replay of the same measurements changes nothing, and a different
    /// measurement of an ended row is a conflict. Rows are matched on their
    /// exact request, scoped window and commit; a stale row is a conflict.
    pub fn record_quota_send_terminal(
        &self,
        send_id: EntityId,
        ended_by: chrono::DateTime<chrono::Utc>,
        measured: &[(WindowRef, Range)],
    ) -> Result<CommitReceipt, ShenkoError> {
        if measured.iter().any(|(_, cost)| Range::new(cost.lower, cost.upper).is_none()) {
            return Err(conflict("attempt cost is not a valid range"));
        }
        let ended_by_ns = instant_ns(ended_by)?;
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let pacer = read_pacer(&tx)?;
                let (request_id, rows) = self.unended_send_rows(&tx, &pacer, send_id, measured)?;
                if rows.is_empty() {
                    let observed_seq: i64 = tx.query_row(
                        "SELECT COALESCE(max(seq),0) FROM commit_log", [], |row| row.get(0),
                    ).map_err(storage_error)?;
                    tx.commit().map_err(storage_error)?;
                    return Ok(self.subject_receipt(
                        CommitRef::new(self.ledger.ledger_id(), LedgerSeq(observed_seq as u64)), vec![],
                    ));
                }
                let commit_seq = self.ledger.allocate_seq(&tx)?;
                let commit = CommitRef::new(self.ledger.ledger_id(), commit_seq);
                end_send_rows(&tx, request_id, rows, ended_by, ended_by_ns, commit)?;
                self.record_subject_commit(&tx, commit, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(self.subject_receipt(
                    commit,
                    vec![UpdatedEntity {
                        entity_id: request_id,
                        record_revision: RecordRevision(0),
                    }],
                ))
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// The attempt rows of one armed send that have no end yet, each checked
    /// against the send's binding, with the cost `measured` for its window.
    /// Every measured window must be bound to the send. An ended row is
    /// final: the same measurement passes, a different one is a conflict.
    fn unended_send_rows<'a>(
        &self,
        tx: &Transaction<'_>,
        pacer: &'a Pacer,
        send_id: EntityId,
        measured: &[(WindowRef, Range)],
    ) -> Result<(EntityId, Vec<UnendedRow<'a>>), ShenkoError> {
        let Some(reservation) = pacer.reservation(&send_id).filter(|reservation|
            reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown))
        else {
            return Err(conflict("quota send has no armed reservation"));
        };
        if measured.iter().any(|(window, _)| !reservation.attempts.iter().any(|bound| &bound.window == window)) {
            return Err(conflict("measured quota window is not bound to the send"));
        }
        let request_id = reservation.admission.request_id;
        let mut rows = Vec::with_capacity(reservation.attempts.len());
        for bound in &reservation.attempts {
            let window = &bound.window;
            if bound.ledger_commit.ledger_id != self.ledger.ledger_id() {
                return Err(conflict("armed attempt is bound to another ledger"));
            }
            let old: Option<String> = tx
                .query_row(
                    "SELECT data FROM quota_attempts WHERE request_id=?1 AND provider_id=?2 AND account_scope_ref=?3 AND window_key=?4 AND commit_seq=?5",
                    params![request_id.to_string(), window.provider_id,
                        window.account_scope_ref, window.window_key, bound.ledger_commit.seq.0 as i64],
                    |r| r.get(0),
                )
                .optional()
                .map_err(storage_error)?;
            let Some(old) = old else {
                return Err(ShenkoError::not_found("quota attempt row"));
            };
            let attempt: LocalAttempt = serde_json::from_str(&old)?;
            if attempt.request_id != request_id
                || attempt.provider_id != window.provider_id
                || attempt.account_scope_ref != window.account_scope_ref
                || attempt.window_key != window.window_key
                || attempt.ledger_commit != bound.ledger_commit
            {
                return Err(conflict("quota attempt identity mismatch"));
            }
            let cost = measured.iter().find(|(measured, _)| measured == window).map(|(_, cost)| *cost);
            if attempt.ended.is_some() {
                // Original evidence can be revisited after a crash
                // or replay. The same facts neither charge again
                // nor move the recorded end.
                if cost.is_some_and(|cost| attempt.billing != AttemptBilling::Settled || attempt.cost != cost) {
                    return Err(conflict("quota attempt already ended with a different measurement"));
                }
                continue;
            }
            rows.push((window, old, attempt, cost));
        }
        Ok((request_id, rows))
    }

    /// Give attempt rows armed before attempt ends were recorded the end
    /// their durable provider-terminal evidence proves. Runs once per
    /// ledger; afterwards it is one row read.
    ///
    /// Only rows armed at or before the recorded boundary and still without
    /// an end are considered; rows armed later get their end live, from the
    /// result itself. A send's evidence is the commit that durably recorded
    /// its provider-terminal result: the subject's own request terminal that
    /// names the send, or a model-child or intervention receipt observed as
    /// remotely completed for the request whose only armed send it is. The
    /// end is one second after that commit's recorded time, which has whole
    /// second resolution, so it is never earlier than the provider finished.
    /// No cost is measured: billing stays as recorded. A send without such
    /// evidence, or whose rows do not match their binding, keeps its charge.
    /// All ends found are recorded in one transaction with the completion
    /// mark, one commit for every send, each send's rows together.
    pub fn reconcile_legacy_quota_attempt_ends(&self) -> Result<Option<CommitReceipt>, ShenkoError> {
        const PENDING: &str = "SELECT armed_through_seq FROM quota_legacy_attempt_ends
            WHERE singleton=1 AND reconciled_seq IS NULL AND armed_through_seq>0";
        let pending: Option<i64> = self.ledger.conn.lock()
            .query_row(PENDING, [], |r| r.get(0))
            .optional()
            .map_err(storage_error)?;
        if pending.is_none() {
            return Ok(None);
        }
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                let Some(armed_through) = tx.query_row(PENDING, [], |r| r.get::<_, i64>(0))
                    .optional().map_err(storage_error)?
                else {
                    return Ok(None);
                };
                let pacer = read_pacer(&tx)?;
                let sends: Vec<String> = tx
                    .prepare("SELECT DISTINCT request_id FROM quota_attempts
                        WHERE ended_by_ns IS NULL AND commit_seq<=?1")
                    .map_err(storage_error)?
                    .query_map([armed_through], |r| r.get(0))
                    .map_err(storage_error)?
                    .collect::<Result<_, _>>()
                    .map_err(storage_error)?;
                let mut completed = None;
                let mut ends = Vec::new();
                for send in sends {
                    let Ok(send_id) = send.parse::<EntityId>() else { continue };
                    let Some(ended_by) = self.recorded_provider_terminal_end(&tx, &pacer, send_id, &mut completed)? else {
                        continue;
                    };
                    let rows = instant_ns(ended_by)
                        .and_then(|ended_by_ns| Ok((ended_by_ns, self.unended_send_rows(&tx, &pacer, send_id, &[])?)));
                    match rows {
                        Ok((ended_by_ns, (request_id, rows))) if !rows.is_empty() =>
                            ends.push((request_id, rows, ended_by, ended_by_ns)),
                        Ok(_) => {}
                        Err(error @ ShenkoError::Storage(_)) => return Err(error),
                        Err(error) => tracing::warn!(%send_id, %error, "legacy quota attempt keeps its charge"),
                    }
                }
                let (seq, receipt) = if ends.is_empty() {
                    let observed: i64 = tx
                        .query_row("SELECT COALESCE(max(seq),0) FROM commit_log", [], |r| r.get(0))
                        .map_err(storage_error)?;
                    (observed, None)
                } else {
                    let commit_seq = self.ledger.allocate_seq(&tx)?;
                    let commit = CommitRef::new(self.ledger.ledger_id(), commit_seq);
                    let mut updated = Vec::with_capacity(ends.len());
                    for (request_id, rows, ended_by, ended_by_ns) in ends {
                        end_send_rows(&tx, request_id, rows, ended_by, ended_by_ns, commit)?;
                        updated.push(UpdatedEntity { entity_id: request_id, record_revision: RecordRevision(0) });
                    }
                    self.record_subject_commit(&tx, commit, 1)?;
                    (commit_seq.0 as i64, Some(self.subject_receipt(commit, updated)))
                };
                tx.execute("UPDATE quota_legacy_attempt_ends SET reconciled_seq=?1 WHERE singleton=1", [seq])
                    .map_err(storage_error)?;
                tx.commit().map_err(storage_error)?;
                Ok(receipt)
            },
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// The latest instant the provider can have finished `send_id`, from the
    /// durable provider-terminal evidence recorded for it on this ledger.
    /// `completed` caches, per request, the earliest remotely completed
    /// model-child or intervention receipt, read once per reconciliation.
    fn recorded_provider_terminal_end(
        &self,
        tx: &Transaction<'_>,
        pacer: &Pacer,
        send_id: EntityId,
        completed: &mut Option<HashMap<String, i64>>,
    ) -> Result<Option<chrono::DateTime<chrono::Utc>>, ShenkoError> {
        let ledger_id = self.ledger.ledger_id();
        let request: Option<String> = tx
            .query_row("SELECT request_id FROM quota_sends WHERE send_id=?1", [send_id.to_string()], |r| r.get(0))
            .optional()
            .map_err(storage_error)?;
        let Some(request) = request else { return Ok(None) };
        let mut recorded: Option<i64> = None;
        // The subject's own request names the send it dispatched.
        let subject: Option<String> = tx
            .query_row(
                "SELECT data FROM subject_request_attempts WHERE request_id=?1 AND send_id=?2",
                params![request, send_id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some(attempt) = subject.and_then(|data|
            serde_json::from_str::<crate::subject_request::SubjectRequestAttempt>(&data).ok())
        {
            for terminal in [attempt.terminal.as_ref(), attempt.resolved_terminal.as_ref()].into_iter().flatten() {
                if terminal.recorded_commit.ledger_id != ledger_id
                    || terminal.outcome.pointer("/termination/kind").and_then(serde_json::Value::as_str)
                        != Some("provider_terminal")
                {
                    continue;
                }
                let secs: Option<i64> = tx
                    .query_row(
                        "SELECT CAST(strftime('%s', created_at) AS INTEGER) FROM commit_log WHERE ledger_id=?1 AND seq=?2",
                        params![ledger_id.to_string(), terminal.recorded_commit.seq.0 as i64],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?
                    .flatten();
                recorded = recorded.into_iter().chain(secs).min();
            }
        }
        // Model-child and intervention receipts name only the request, so
        // they prove this send only when it is the request's one armed send.
        if recorded.is_none() {
            let completed = match completed {
                Some(completed) => completed,
                None => completed.insert(remote_completed_requests(tx, ledger_id)?),
            };
            if let Some(secs) = completed.get(&request) {
                let request_id = request.parse::<EntityId>()
                    .map_err(|_| conflict("quota_sends row has a malformed request id"))?;
                let armed: Vec<EntityId> = quota_request_sends(tx, request_id)?
                    .into_iter()
                    .map(|(send, _)| send)
                    .filter(|send| pacer.reservation(send).is_some_and(|reservation|
                        reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown)))
                    .collect();
                if armed == [send_id] {
                    recorded = Some(*secs);
                }
            }
        }
        Ok(recorded
            .and_then(|secs| secs.checked_add(1))
            .and_then(|secs| chrono::DateTime::from_timestamp(secs, 0)))
    }
}

/// One attempt row of a send still without an end: its bound window, the
/// stored row, the parsed attempt and the measured cost, if any.
type UnendedRow<'a> = (&'a WindowRef, String, LocalAttempt, Option<Range>);

/// Record `ended_by` on every row of one send under `commit` and settle the
/// measured costs, guarded against a concurrently rewritten row.
fn end_send_rows(
    tx: &Transaction<'_>,
    request_id: EntityId,
    rows: Vec<UnendedRow<'_>>,
    ended_by: chrono::DateTime<chrono::Utc>,
    ended_by_ns: i64,
    commit: CommitRef,
) -> Result<(), ShenkoError> {
    for (window, old, mut attempt, cost) in rows {
        if let Some(cost) = cost {
            attempt.cost = cost;
            attempt.billing = AttemptBilling::Settled;
        }
        attempt.ended = Some(shenko_quota::AttemptEnded { by: ended_by, commit });
        let changed = tx
            .execute(
                "UPDATE quota_attempts SET data=?6, ended_by_ns=?8 WHERE request_id=?1 AND provider_id=?2 AND account_scope_ref=?3 AND window_key=?4 AND commit_seq=?5 AND data=?7",
                params![request_id.to_string(), window.provider_id,
                    window.account_scope_ref, window.window_key, attempt.ledger_commit.seq.0 as i64,
                    serde_json::to_string(&attempt)?, old, ended_by_ns],
            )
            .map_err(storage_error)?;
        if changed != 1 {
            return Err(conflict("stale quota attempt row"));
        }
    }
    Ok(())
}

/// Per request id, the earliest local commit time (unix seconds) of a
/// model-child or intervention receipt that observed the provider complete
/// the request. Those receipts are recorded only for provider-terminal
/// results.
fn remote_completed_requests(
    tx: &Transaction<'_>,
    ledger_id: EntityId,
) -> Result<HashMap<String, i64>, ShenkoError> {
    let mut stmt = tx
        .prepare(
            "SELECT json_extract(e.data,'$.source_event_key'), MIN(CAST(strftime('%s', c.created_at) AS INTEGER))
             FROM evidence_receipts e JOIN commit_log c ON c.ledger_id=?1 AND c.seq=e.updated_commit_seq
             WHERE json_extract(e.data,'$.observation_level')='remote_completed'
               AND ((json_extract(e.data,'$.source_id')=?2 AND json_extract(e.data,'$.source_event_key') LIKE 'model-request:%')
                 OR (json_extract(e.data,'$.source_id')=?3 AND json_extract(e.data,'$.source_event_key') LIKE 'pma-request:%'))
             GROUP BY 1",
        )
        .map_err(storage_error)?;
    let rows = stmt
        .query_map(
            params![ledger_id.to_string(), crate::external::MODEL_CHILD_STEP_OPERATION, crate::external::PMA_OPERATION],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
        )
        .map_err(storage_error)?;
    let mut completed = HashMap::new();
    for row in rows {
        let (key, secs) = row.map_err(storage_error)?;
        let request = key.strip_prefix("model-request:").or_else(|| key.strip_prefix("pma-request:"));
        if let (Some(request), Some(secs)) = (request, secs) {
            completed.insert(request.to_owned(), secs);
        }
    }
    Ok(completed)
}

#[cfg(test)]
mod work_evidence_tests {
    use super::*;
    use crate::context_windows::StoredContextWindow;
    use crate::subject_request::{SubjectRequestAttempt, SubjectRequestState, SubjectRequestTerminal};
    use shenko_types::ids::{BranchId, ControllerEpoch, RuntimeGeneration};
    use shenko_types::object::Digest;
    use shenko_types::subject::*;

    fn start_subject(store: &Store) -> anyhow::Result<EntityId> {
        let seed = store.cas.seal_object(b"seed", "text/plain", "test", "raw", 1)?.object;
        let agent = EntityId::new();
        let genesis_id = EntityId::new();
        let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
        let genesis = SubjectGenesis {
            genesis_id, subject_id: agent, bootstrap_id: EntityId::new(), launch_id: EntityId::new(),
            seed_manifest_ref: seed.clone(), initial_profile_ref: seed.clone(), home_manifest_ref: seed.clone(),
            bootstrap_event_ref: seed.clone(), created_commit: commit,
        };
        let head = SubjectBranchHead {
            branch_origin: None, agent_id: agent, branch_id: BranchId::new(), subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1), software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id: commit.ledger_id, genesis_id }, committed_step_no: 0,
            committed_step_id: None, committed_at: commit, next_step_id: EntityId::new(), mode: SubjectMode::Active,
            mode_reason_ref: None, record_revision: RecordRevision(0),
        };
        let first = SubjectStep {
            step_id: head.next_step_id, branch_id: head.branch_id.clone(), step_no: 1, expected_parent_commit: commit,
            controller_epoch: head.controller_epoch, software_generation: head.software_generation.clone(),
            state: SubjectStepState::Planned, input_plan_ref: None, context_revision: None, active_request_id: None,
            active_attempt_id: None, model_result_ref: None, model_outcome_ref: None, decision_ref: None,
            commit_ref: None, retry_reason_ref: None, record_revision: RecordRevision(0), created_by_step_id: None,
        };
        let task = shenko_types::task::TaskRecord::subject_root(head.subject_root_task_id, agent, seed, commit);
        store.initialize_genesis(&genesis, &head, &first, &task)?;
        let scope = EntityId(head.branch_id.0);
        let root = StoredContextWindow {
            window_id: EntityId::new(), generation: 0, body: r#"{"model_generation":0}"#.into(), derivatives: vec![],
        };
        store.append_context_window(scope, None, None, &root)?;
        let bound = StoredContextWindow {
            window_id: EntityId::new(), generation: 1, body: r#"{"model_generation":1}"#.into(), derivatives: vec![],
        };
        store.rebind_context_model_generation(scope, root.window_id, 0, 1, &Digest::blake3(b"profile").0, &bound)?;
        Ok(agent)
    }

    fn arm(store: &Store, agent: EntityId) -> anyhow::Result<EntityId> {
        let (head, mut step) = store.load_subject(agent)?;
        if step.state == SubjectStepState::Planned {
            let scope = EntityId(head.branch_id.0);
            store.stage_subject_inputs(&head, &step, &[])?;
            let plan = serde_json::json!({
                "schema_version":12, "step_id":step.step_id, "step_no":step.step_no, "events":[], "semantic_wait":null,
                "context":{"source":{"scope_id":scope, "source_commit_seq":store.current_commit_seq()?,
                    "leaf_seq":store.session_leaf_seq(scope)?, "input_raw_event_ids":[],
                    "window_id":store.context_window_head_id(scope)?, "window_generation":1, "model_generation":1},
                    "profile_digest":Digest::blake3(b"profile")},
            });
            step.input_plan_ref = Some(store.cas.seal_object(&serde_json::to_vec(&plan)?, "application/json",
                "input_plans", "subject_step_input", 12)?.object);
            step.state = SubjectStepState::Preparing;
            let previous = step.record_revision;
            step.record_revision.0 += 1;
            store.upsert_step(&step, &head, previous)?;
        }
        let request_id = EntityId::new();
        let attempt = SubjectRequestAttempt {
            schema_version: 1, request_id, attempt_id: EntityId::new(), agent_id: agent, step_id: step.step_id,
            send_id: None, state: SubjectRequestState::Armed, input_plan_ref: step.input_plan_ref.clone().unwrap(),
            payload_digest: Digest::blake3(b"payload"), provider_binding_digest: Digest::blake3(b"binding"),
            terminal: None, resolved_terminal: None, created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
        };
        step.active_request_id = Some(request_id);
        step.state = SubjectStepState::AwaitingModel;
        step.retry_reason_ref = None;
        let previous = step.record_revision;
        step.record_revision.0 += 1;
        store.arm_subject_request(&attempt)?;
        store.upsert_step_arming_request(&step, &head, previous, None, &attempt)?;
        Ok(request_id)
    }

    fn commit_result(store: &Store, agent: EntityId) -> anyhow::Result<()> {
        let (head, mut step) = store.load_subject(agent)?;
        let raw = store.cas.seal_object(b"done", "text/plain", "test", "raw", 1)?.object;
        let outcome = SubjectModelOutcome {
            schema_version: 2, tool_calls: vec![], request_id: step.active_request_id.unwrap(), result_ref: raw.clone(),
            stop_reason: "end_turn".into(), raw_response: r#"{"stop_reason":"end_turn"}"#.into(), usage: None,
        };
        step.model_result_ref = Some(raw.clone());
        step.model_outcome_ref = Some(store.cas.seal_object(&serde_json::to_vec(&outcome)?, "application/json",
            "model_outcomes", "SubjectModelOutcome", 2)?.object);
        step.state = SubjectStepState::ResultRecorded;
        let previous = step.record_revision;
        step.record_revision.0 += 1;
        store.upsert_step(&step, &head, previous)?;
        let decision = StepDecision {
            schema_version: 8, step_id: step.step_id,
            output: shenko_types::output::ParsedOutput {
                direct_input_ids: vec![], schema_version: 5, step_id: step.step_id,
                raw_ref: raw, text: "done".into(), controls: vec![],
            },
            identity_intent: None, input_plan_ref: step.input_plan_ref.clone().unwrap(),
            model_result_ref: step.model_result_ref.clone(), applied_steering_refs: vec![], event_dispositions: vec![],
            delegated_task_intents: vec![], child_dialogue_intents: vec![], memory_intents: vec![], policy_intents: vec![],
            publication_intents: vec![], pending_obligations: vec![], attention_policy: None, evidence_refs: vec![],
            unknown_acknowledgements: vec![], successor_step_id: EntityId::new(),
        };
        step.decision_ref = Some(store.cas.seal_object(&serde_json::to_vec(&decision)?, "application/json",
            "test", "StepDecision", 8)?.object);
        step.state = SubjectStepState::Committed;
        step.record_revision.0 += 1;
        store.commit_step_and_advance_head(&step, &head, decision.successor_step_id)?;
        Ok(())
    }

    #[test]
    fn terminal_rounds_count_retries_but_only_one_committed_step() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("head.db"), dir.path().join("cas"))?;
        let agent = start_subject(&store)?;
        let check = |agent, rounds, useful| -> anyhow::Result<()> {
            let evidence = store.quota_work_evidence(agent)?;
            let head = CommitRef::new(store.ledger.ledger_id(), LedgerSeq(store.current_commit_seq()?));
            assert_eq!(evidence, (rounds > 0).then_some(shenko_quota::WorkEvidence {
                unit: shenko_quota::WorkUnit::CommittedSubjectStep,
                rounds_observed: rounds, useful_observed: useful, evidence: head,
            }));
            Ok(())
        };
        check(agent, 0, 0)?;
        let first = arm(&store, agent)?;
        check(agent, 0, 0)?;
        store.mark_subject_request_dispatched(first)?;
        check(agent, 0, 0)?;
        store.record_subject_request_terminal(first, &SubjectRequestTerminal {
            outcome: serde_json::json!({"status":{"rejected":{"http_status":429}},"termination":{"kind":"transport_rejected"}}),
            result_ref: None, recorded_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
        })?;
        check(agent, 1, 0)?;
        let (head, mut step) = store.load_subject(agent)?;
        let retry = SubjectRetryEvidence { request_id: first, fact: InferenceRetryFact::ProviderRejected { http_status: 429 } };
        step.retry_reason_ref = Some(store.cas.seal_object(&serde_json::to_vec(&retry)?, "application/json",
            "test", "SubjectRetryEvidence", 1)?.object);
        step.state = SubjectStepState::RetryPending;
        let previous = step.record_revision;
        step.record_revision.0 += 1;
        store.upsert_step(&step, &head, previous)?;
        let finish = |agent| -> anyhow::Result<()> {
            let id = arm(&store, agent)?;
            store.mark_subject_request_dispatched(id)?;
            store.record_subject_request_terminal(id, &SubjectRequestTerminal {
                outcome: serde_json::json!({"status":"success","termination":{"kind":"provider_terminal"}}),
                result_ref: None, recorded_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
            })?;
            Ok(())
        };
        finish(agent)?;
        check(agent, 2, 0)?;
        commit_result(&store, agent)?;
        check(agent, 2, 1)?;
        finish(agent)?;
        check(agent, 3, 1)?;
        let other = start_subject(&store)?;
        finish(other)?;
        check(other, 1, 0)?;
        check(agent, 3, 1)?;
        // A bare state in an older ledger must still count beside JSON strings.
        store.ledger.conn.lock().execute(
            "UPDATE subject_request_attempts SET state=?1 WHERE request_id=?2", ["terminal", &first.to_string()],
        )?;
        check(agent, 3, 1)?;
        Ok(())
    }
}
