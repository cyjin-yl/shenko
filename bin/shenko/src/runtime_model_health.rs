//! Actual configured-model observations shared by candidacy and inference
//! admission. Resident heartbeats never renew this proof, and read-only
//! metadata probes never masquerade as completed model generations.
use std::{sync::Arc, time::Duration};

use anyhow::{Result, ensure};
use shenko_broker::{BindingUsability, InferenceHealthObserver, inference_usability};
use shenko_broker::broker::{Broker, BrokerHandle};
use shenko_broker::request::{InferenceResult, ProviderBinding};
use shenko_node::{
    ModelEligibility, ModelUsabilityEvidence, ModelUsabilityOutcome, ModelUsabilitySource,
    RECOVERY_PROBE_BASE_SECS, RecoveryProbeSchedule,
};
use shenko_store::Store;
use shenko_types::{ids::EntityId, object::{Digest, ObjectRef}};
use tokio_util::sync::CancellationToken;

const PROBE_DEADLINE: Duration = Duration::from_secs(15);
const PROBE_INTERVAL: Duration = Duration::from_secs(30);
const EVIDENCE_LIFETIME_MINUTES: i64 = 15;
/// An unchanged metadata probe is retained again only after this long, well
/// inside the evidence lifetime. Probing still happens every interval; what
/// is skipped is re-sealing an identical observation and its ledger commit.
const UNCHANGED_PROBE_RENEWAL_MINUTES: i64 = 5;

type HealthClock = Arc<dyn Fn() -> chrono::DateTime<chrono::Utc> + Send + Sync>;

#[async_trait::async_trait]
trait MetadataProber: Send + Sync {
    async fn probe_metadata(&self) -> Result<shenko_broker::BindingProbe>;
}

#[async_trait::async_trait]
impl MetadataProber for BrokerHandle {
    async fn probe_metadata(&self) -> Result<shenko_broker::BindingProbe> {
        self.probe_binding(shenko_broker::ProbeScope::ModelMetadata).await
    }
}

fn advance_routine_tick(
    next_routine: tokio::time::Instant,
    now: tokio::time::Instant,
) -> tokio::time::Instant {
    if next_routine > now {
        return next_routine;
    }
    let elapsed = now.saturating_duration_since(next_routine);
    let interval_nanos = PROBE_INTERVAL.as_nanos();
    let steps = (elapsed.as_nanos() / interval_nanos) + 1;
    let delta = PROBE_INTERVAL.saturating_mul(u32::try_from(steps).unwrap_or(u32::MAX));
    next_routine + delta
}

pub(crate) struct RuntimeModelHealth {
    store: Arc<Store>,
    profile_digest: Digest,
    binding_digest: Digest,
    observation_head: parking_lot::Mutex<Option<ObjectRef>>,
    /// Signature (observation without its time) and retention time of the
    /// last retained metadata probe.
    last_probe: parking_lot::Mutex<Option<(Digest, chrono::DateTime<chrono::Utc>)>>,
    binding: Option<ProviderBinding>,
    /// This handle owns a provider registry, but no dispatch loop is started
    /// for probing. It cannot accidentally consume an inference reservation.
    probe: Option<Arc<dyn MetadataProber>>,
    eligibility: Arc<parking_lot::RwLock<ModelEligibility>>,
    changed: tokio::sync::Notify,
    /// Dedicated wakeup for `spawn_monitor` so monitor rescheduling never
    /// competes with `ModelGate`'s single-owner `changed` notification.
    monitor_wake: tokio::sync::watch::Sender<u64>,
    /// Process-local retry floor applied when a due recovery probe cannot
    /// advance durable eligibility (e.g., local store write error or a small
    /// clock put-back). Never grants eligibility; only keeps `refusal()`
    /// honest about the actual next probe time.
    retry_floor: parking_lot::Mutex<Option<chrono::DateTime<chrono::Utc>>>,
    clock: HealthClock,
}

impl RuntimeModelHealth {
    pub(crate) fn now(&self) -> chrono::DateTime<chrono::Utc> {
        (self.clock)()
    }

    pub(crate) fn eligibility(&self) -> Arc<parking_lot::RwLock<ModelEligibility>> {
        Arc::clone(&self.eligibility)
    }

    pub(crate) fn is_eligible(&self, runtime_id: EntityId) -> bool {
        self.eligibility
            .read()
            .candidate_at(runtime_id, &self.profile_digest, None, self.now())
            .is_some()
    }

    pub(crate) fn restoration_evidence(&self, runtime_id: EntityId) -> Option<Digest> {
        self.eligibility
            .read()
            .candidate_at(runtime_id, &self.profile_digest, None, self.now())?
            .usability
            .map(|evidence| evidence.evidence_digest)
    }

    pub(crate) fn refusal(&self, runtime_id: EntityId) -> Option<serde_json::Value> {
        let eligibility = self.eligibility.read();
        let now = self.now();
        if eligibility
            .candidate_at(runtime_id, &self.profile_digest, None, now)
            .is_some()
        {
            return None;
        }
        let mut facts = eligibility.evidence_facts_at(now);
        if let Some(floor) = *self.retry_floor.lock()
            && !facts["generation_blocked"].as_bool().unwrap_or(false)
        {
            for key in ["next_recovery_probe_after", "retry_after"] {
                let existing = facts[key]
                    .as_str()
                    .and_then(|raw| chrono::DateTime::parse_from_rfc3339(raw).ok())
                    .map(|dt| dt.with_timezone(&chrono::Utc));
                if existing.is_none_or(|ts| floor > ts) {
                    facts[key] = serde_json::json!(floor);
                }
            }
        }
        Some(facts)
    }

    pub(crate) async fn wait_for_change(&self) {
        self.changed.notified().await;
    }

    fn notify_changed(&self) {
        self.changed.notify_waiters();
        self.changed.notify_one(); // Retain one notification across check/wait races.
        self.monitor_wake.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    fn set_retry_floor(&self, floor: Option<chrono::DateTime<chrono::Utc>>) {
        let mut slot = self.retry_floor.lock();
        if *slot != floor {
            *slot = floor;
            drop(slot);
            // Notify blocked UI / ModelGate consumers so the displayed retry
            // timestamp stays honest without self-waking `spawn_monitor`.
            self.changed.notify_waiters();
            self.changed.notify_one();
        }
    }

    /// Bind ordinary successful/explicitly rejected inference to the same
    /// state as the initial probe. A different sealed binding cannot inherit
    /// another endpoint/model's proof just because its display name matches.
    pub(crate) fn attach_broker(self: &Arc<Self>, handle: &BrokerHandle) -> Result<()> {
        ensure!(self.binding.as_ref() == Some(handle.binding()),
            "inference binding differs from the model-health observation; rebuild eligibility for the new binding");
        handle.set_health_observer(self.clone());
        Ok(())
    }

    pub(crate) fn retain<T: serde::Serialize>(&self, outcome: BindingUsability, source: ModelUsabilitySource,
        observed_at: chrono::DateTime<chrono::Utc>, observation: &T) -> Result<()> {
        // One local observer serializes the evidence chain. The eligibility
        // lock is cloned/released before CAS/SQLite and never crosses Node.
        let mut head = self.observation_head.lock();
        let bytes = serde_json::to_vec(observation)?;
        let original = self.store.cas.seal_object(&bytes, "application/json", "model-health", "model-health-observation", 1)?.object;
        let valid_until = observed_at + chrono::Duration::minutes(EVIDENCE_LIFETIME_MINUTES);
        let evidence_bytes = serde_json::to_vec(&serde_json::json!({
            "schema_version":1,"profile_digest":self.profile_digest,"binding":self.binding,
            "source":source,"outcome":outcome,"observed_at":observed_at,
            "valid_until":valid_until,"original_ref":original,
            "generation_success_claimed": matches!(&source, ModelUsabilitySource::Inference { .. })
                && outcome == BindingUsability::Available,
        }))?;
        let evidence = self.store.cas.seal_object(&evidence_bytes, "application/json", "model-health", "model-usability-evidence", 1)?.object;
        let outcome = match outcome {
            BindingUsability::Available => ModelUsabilityOutcome::Available,
            BindingUsability::Unavailable => ModelUsabilityOutcome::Unavailable,
            BindingUsability::BindingRejected => ModelUsabilityOutcome::BindingRejected,
            BindingUsability::Unknown => ModelUsabilityOutcome::Unknown,
        };
        let mut next = self.eligibility.read().clone();
        next.observe(self.profile_digest.clone(), outcome, ModelUsabilityEvidence {
            evidence_digest: evidence.digest.clone(), source, observed_at, valid_until,
        })?;
        let snapshot = self.store.cas.seal_object(&serde_json::to_vec(&serde_json::json!({
            "schema_version":1,"binding_digest":self.binding_digest,
            "previous_ref":head.as_ref(),"observation_ref":evidence,"eligibility":next,
        }))?, "application/json", "model-health", "model-health-state", 1)?.object;
        if let Err(error) = self.store.record_local_model_health(&self.binding_digest, head.as_ref(), &snapshot) {
            // A failed local journal cannot authorize a fresh success. An
            // observed refusal still withdraws in-memory eligibility promptly.
            if matches!(outcome, ModelUsabilityOutcome::Unavailable | ModelUsabilityOutcome::BindingRejected) {
                *self.eligibility.write() = next;
                self.notify_changed();
            }
            return Err(error.into());
        }
        *head = Some(snapshot);
        let clear_floor = !matches!(
            next.recovery_probe_schedule_at(self.now()),
            RecoveryProbeSchedule::RecoveryAt(due) if due <= self.now()
        );
        *self.eligibility.write() = next;
        if clear_floor {
            *self.retry_floor.lock() = None;
        }
        self.notify_changed();
        Ok(())
    }

    /// Retain a metadata probe unless it repeats the last retained one and
    /// retaining it could only renew a still-recent proof. An `Unknown`
    /// probe never renews or shortens evidence, and a settled `Available`
    /// one only renews it; `Unavailable` always counts toward the failure
    /// threshold, a due recovery probe always advances its backoff schedule,
    /// and any change in the observation is retained at once.
    fn retain_probe<T: serde::Serialize>(&self, outcome: BindingUsability,
        observed_at: chrono::DateTime<chrono::Utc>, observation: &T) -> Result<()> {
        let mut timeless = serde_json::to_value(observation)?;
        if let Some(fields) = timeless.as_object_mut() { fields.remove("observed_at"); }
        let signature = Digest::blake3(&serde_json::to_vec(&(outcome, timeless))?);
        let now = self.now();
        let repeats = self.last_probe.lock().as_ref().is_some_and(|(previous, retained_at)| {
            *previous == signature
                && now < *retained_at + chrono::Duration::minutes(UNCHANGED_PROBE_RENEWAL_MINUTES)
        });
        let renews_only = match outcome {
            BindingUsability::Unknown => !self.eligibility.read().is_recovery_probe_due_at(observed_at),
            BindingUsability::Available => self.eligibility.read().is_settled_available_at(now),
            BindingUsability::Unavailable | BindingUsability::BindingRejected => false,
        };
        if repeats && renews_only { return Ok(()); }
        self.retain(outcome, ModelUsabilitySource::CapabilityProbe, observed_at, observation)?;
        *self.last_probe.lock() = Some((signature, now));
        Ok(())
    }

    async fn probe_once(&self, cancel: &CancellationToken) {
        let Some(prober) = &self.probe else { return; };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _completed_probe = tokio::time::timeout(PROBE_DEADLINE, prober.probe_metadata()) => _completed_probe,
        };
        let observed = match result {
            Ok(Ok(probe)) => self.retain_probe(probe.usability, probe.observed_at, &probe),
            Ok(Err(error)) => self.retain_probe(BindingUsability::Unknown, self.now(),
                &serde_json::json!({"probe_error":format!("{error:#}"),"generation_started":false})),
            Err(_) => self.retain_probe(BindingUsability::Unknown, self.now(),
                &serde_json::json!({"probe_deadline_ms":PROBE_DEADLINE.as_millis(),
                    "outcome":"unknown","generation_started":false})),
        };
        if let Err(error) = observed {
            // No retained evidence means no renewed proof. Deterministic
            // recovery and factual ingress need not terminate with this read.
            tracing::warn!(%error, "model usability observation could not be retained");
        }
    }

    /// Caller owns and joins this finite-lifetime worker with its runtime.
    /// Unknown observations leave the old evidence's ORIGINAL expiry intact;
    /// only a new actual probe/result can refresh a usable observation.
    /// When blocked awaiting recovery, probes are scheduled strictly against
    /// `next_recovery_probe_after` (with bounded backoff on continued outage)
    /// and wake immediately on eligibility transitions or cancellation.
    pub(crate) fn spawn_monitor(self: &Arc<Self>, cancel: CancellationToken) -> tokio::task::JoinHandle<()> {
        let health = Arc::clone(self);
        tokio::spawn(async move {
            if health.probe.is_none() {
                cancel.cancelled().await;
                return;
            }
            let mut wake = health.monitor_wake.subscribe();
            let mut next_routine = if health.last_probe.lock().is_some() {
                tokio::time::Instant::now() + PROBE_INTERVAL
            } else {
                tokio::time::Instant::now()
            };
            let mut min_retry_at: Option<tokio::time::Instant> = None;
            loop {
                if cancel.is_cancelled() {
                    break;
                }
                let now_utc = health.now();
                let now_inst = tokio::time::Instant::now();
                let schedule = health.eligibility.read().recovery_probe_schedule_at(now_utc);
                let target_inst = match schedule {
                    RecoveryProbeSchedule::RecoveryAt(due) => {
                        let wait = due
                            .signed_duration_since(now_utc)
                            .to_std()
                            .unwrap_or(Duration::ZERO);
                        let planned = now_inst + wait;
                        min_retry_at.map_or(planned, |floor| planned.max(floor))
                    }
                    RecoveryProbeSchedule::HalfOpenUntil(until) => {
                        let until_wait = until
                            .signed_duration_since(now_utc)
                            .to_std()
                            .unwrap_or(Duration::ZERO);
                        next_routine.min(now_inst + until_wait)
                    }
                    RecoveryProbeSchedule::Routine => next_routine,
                };
                if target_inst > now_inst {
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => break,
                        _changed = wake.changed() => {
                            if _changed.is_err() { break; }
                            let cur_utc = health.now();
                            let still_due_now = matches!(
                                health.eligibility.read().recovery_probe_schedule_at(cur_utc),
                                RecoveryProbeSchedule::RecoveryAt(due) if due <= cur_utc
                            );
                            if !still_due_now {
                                min_retry_at = None;
                                health.set_retry_floor(None);
                            }
                            continue;
                        }
                        _ = tokio::time::sleep_until(target_inst) => {}
                    }
                    if cancel.is_cancelled() {
                        break;
                    }
                }
                // Unconditionally re-evaluate eligibility right before dispatch
                // so a routine tick or simultaneous wake/timer race can never
                // probe into a newly established recovery cooldown.
                let dispatch_utc = health.now();
                let dispatch_schedule = health.eligibility.read().recovery_probe_schedule_at(dispatch_utc);
                if matches!(dispatch_schedule, RecoveryProbeSchedule::RecoveryAt(due) if dispatch_utc < due) {
                    min_retry_at = None;
                    health.set_retry_floor(None);
                    continue;
                }
                if let RecoveryProbeSchedule::HalfOpenUntil(until) = schedule
                    && dispatch_utc >= until
                {
                    continue;
                }
                health.probe_once(&cancel).await;
                let after_inst = tokio::time::Instant::now();
                let after_utc = health.now();
                next_routine = advance_routine_tick(next_routine, after_inst);
                let after_schedule = health.eligibility.read().recovery_probe_schedule_at(after_utc);
                let made_progress = match (dispatch_schedule, after_schedule) {
                    (
                        RecoveryProbeSchedule::RecoveryAt(before_due),
                        RecoveryProbeSchedule::RecoveryAt(after_due),
                    ) => after_due > after_utc && after_due > before_due,
                    (_, RecoveryProbeSchedule::RecoveryAt(after_due)) => after_due > after_utc,
                    _ => true,
                };
                if !made_progress {
                    // The due recovery probe did not advance eligibility (e.g.,
                    // local store write error or a small clock put-back). Apply
                    // a process-local retry floor and surface it in `refusal()`
                    // so neither upstream nor SQLite is spun and WebUI stays honest.
                    min_retry_at = Some(after_inst + PROBE_INTERVAL);
                    health.set_retry_floor(Some(
                        after_utc + chrono::Duration::seconds(RECOVERY_PROBE_BASE_SECS),
                    ));
                } else {
                    min_retry_at = None;
                    health.set_retry_floor(None);
                }
                let _ = wake.borrow_and_update();
            }
        })
    }
}

impl InferenceHealthObserver for RuntimeModelHealth {
    fn observe(&self, binding: &ProviderBinding, result: &InferenceResult) -> Result<()> {
        if self.binding.as_ref() != Some(binding) { return Ok(()); }
        self.retain(inference_usability(result), ModelUsabilitySource::Inference { request_id: result.request_id },
            self.now(), result)
    }
}

/// Empty configuration returns immediately without provider I/O and remains
/// ineligible. Invalid setup/read failures likewise preserve recovery-only
/// operation. The configured profile and exact runtime binding are both bound
/// into retained evidence before usable eligibility is published.
pub(crate) async fn initial_probe(profile: &shenko_seed::ModelProfile, store: Arc<Store>,
    cancel: &CancellationToken, endpoints: Option<&shenko_ui::endpoints::Endpoints>) -> Result<Arc<RuntimeModelHealth>> {
    let profile_digest = Digest::blake3(&serde_json::to_vec(profile)?);
    let mut construction_error = None;
    let probe = if profile.configured {
        match endpoints.map_or_else(Broker::new, |endpoints| endpoints.broker()) {
            Ok((_broker, handle)) if profile.model.as_deref() == Some(handle.binding().model()) => Some(handle),
            Ok((_broker, handle)) => {
                construction_error = Some(format!("configured model {:?} differs from broker binding {}", profile.model, handle.binding().model()));
                None
            }
            Err(error) => { construction_error = Some(format!("{error:#}")); None }
        }
    } else { None };
    let binding = probe.as_ref().map(|handle| handle.binding().clone());
    // The binding contains endpoint/model and a non-secret credential
    // fingerprint. A restart under the same binding must recover its failures.
    let binding_digest = Digest::blake3(&serde_json::to_vec(&(profile_digest.clone(), &binding))?);
    let restored = store.local_model_health(&binding_digest).and_then(|head| {
        let state = head.as_ref().map(|reference| -> Result<ModelEligibility, shenko_types::error::ShenkoError> {
            let body: serde_json::Value = serde_json::from_slice(&store.cas.read_object(&reference.digest)?)?;
            Ok(serde_json::from_value(body["eligibility"].clone())?)
        }).transpose()?.unwrap_or_default();
        Ok((head, state))
    });
    let (observation_head, eligibility, probe) = match restored {
        Ok((head, state)) => (head, state, probe.map(|handle| Arc::new(handle) as Arc<dyn MetadataProber>)),
        Err(error) => {
            // Unreadable prior health is a recovery debt, never permission to
            // erase a refusal by probing a separately authorized metadata API.
            construction_error = Some(format!("retained model health unreadable: {error}"));
            (None, ModelEligibility::default(), None)
        }
    };
    let (monitor_wake, _) = tokio::sync::watch::channel(0_u64);
    let health = Arc::new(RuntimeModelHealth {
        store, profile_digest, binding, binding_digest,
        observation_head: parking_lot::Mutex::new(observation_head), probe,
        last_probe: parking_lot::Mutex::new(None),
        eligibility: Arc::new(parking_lot::RwLock::new(eligibility)),
        changed: tokio::sync::Notify::new(),
        monitor_wake,
        retry_floor: parking_lot::Mutex::new(None),
        clock: Arc::new(chrono::Utc::now),
    });
    let now = health.now();
    if let Some(error) = construction_error {
        if let Err(retain_error) = health.retain(BindingUsability::Unknown, ModelUsabilitySource::CapabilityProbe,
            now, &serde_json::json!({"configuration_error":error,"generation_started":false})) {
            tracing::warn!(%retain_error, "invalid model configuration remains ineligible without a retained diagnostic");
        }
    } else if profile.configured && !health.eligibility.read().is_settled_available_at(now) {
        let in_recovery_cooldown = matches!(
            health.eligibility.read().recovery_probe_schedule_at(now),
            RecoveryProbeSchedule::RecoveryAt(due) if now < due
        );
        if !in_recovery_cooldown {
            // A proof from before the restart that still holds is as good as it
            // was then; the monitor asks again at once instead of the start.
            health.probe_once(cancel).await;
        }
    }
    Ok(health)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use shenko_broker::{
        BackendCapabilitySnapshot, BackendFamily, BoundedStreamPublisher, EffectiveInference,
        InferenceRequest, InferenceResponse, InferenceStatus, ProbeScope, ProviderProfile,
        ProviderRuntime, RequestPurpose, StreamOutcome, TerminationEvidence, TerminationKind,
        TokenCount, TransportKind,
    };

    #[derive(Clone, Copy)]
    enum ProbeBehavior {
        Available,
        Unreachable,
        Http503,
        Hang,
    }

    struct TestProbeRuntime {
        profile: ProviderProfile,
        behavior: Arc<parking_lot::Mutex<ProbeBehavior>>,
        probe_delay: Arc<parking_lot::Mutex<Duration>>,
        probed_at: Arc<parking_lot::Mutex<Vec<chrono::DateTime<chrono::Utc>>>>,
        probe_started: Arc<tokio::sync::Notify>,
        clock: HealthClock,
    }

    #[async_trait::async_trait]
    impl ProviderRuntime for TestProbeRuntime {
        fn profile(&self) -> &ProviderProfile {
            &self.profile
        }

        fn binding(&self) -> ProviderBinding {
            self.profile.binding()
        }

        async fn complete(&self, _request: &InferenceRequest) -> Result<InferenceResponse> {
            Err(anyhow::anyhow!("test probe runtime does not execute completions"))
        }

        async fn stream(
            &self,
            _request: &InferenceRequest,
            _publisher: &BoundedStreamPublisher,
        ) -> Result<StreamOutcome> {
            Err(anyhow::anyhow!("test probe runtime does not execute streams"))
        }

        async fn count_tokens(&self, _request: &InferenceRequest) -> Result<TokenCount> {
            Err(anyhow::anyhow!("test probe runtime does not count tokens"))
        }

        async fn probe(&self) -> Result<BackendCapabilitySnapshot> {
            self.probe_scope(ProbeScope::Full).await
        }

        async fn probe_scope(&self, scope: ProbeScope) -> Result<BackendCapabilitySnapshot> {
            assert_eq!(scope, ProbeScope::ModelMetadata, "monitor must only issue read-only metadata probes");
            self.probed_at.lock().push((self.clock)());
            self.probe_started.notify_waiters();
            let delay = *self.probe_delay.lock();
            if !delay.is_zero() {
                tokio::time::sleep(delay).await;
            }
            let behavior = *self.behavior.lock();
            let raw_evidence = match behavior {
                ProbeBehavior::Available => vec![serde_json::json!({
                    "data": [{ "id": self.profile.model_id, "max_model_len": 32768 }]
                })],
                ProbeBehavior::Unreachable => vec![serde_json::json!({
                    "probe_error": "connection refused"
                })],
                ProbeBehavior::Http503 => vec![serde_json::json!({
                    "probe_endpoint": "/v1/models",
                    "probe_http_status": 503,
                    "probe_error": "HTTP 503 Service Unavailable"
                })],
                ProbeBehavior::Hang => {
                    std::future::pending::<()>().await;
                    Vec::new()
                }
            };
            Ok(BackendCapabilitySnapshot {
                capability_id: "fixture-probe".into(),
                provider_implementation_digest: "fixture-digest".into(),
                backend_family: BackendFamily::OpenAiCompatible,
                backend_build: None,
                transport: TransportKind::HttpSse,
                configuration_digest: None,
                engine_incarnation: None,
                model_fingerprint: None,
                tokenizer_fingerprint: None,
                template_fingerprint: None,
                toolset_digest: None,
                operations: Vec::new(),
                capacities: Vec::new(),
                raw_evidence,
            })
        }
    }

    struct TestMetadataProber {
        handle: BrokerHandle,
        clock: HealthClock,
        forced_observed_at: Arc<parking_lot::Mutex<Option<chrono::DateTime<chrono::Utc>>>>,
    }

    #[async_trait::async_trait]
    impl MetadataProber for TestMetadataProber {
        async fn probe_metadata(&self) -> Result<shenko_broker::BindingProbe> {
            let mut probe = self.handle.probe_binding(ProbeScope::ModelMetadata).await?;
            probe.observed_at = self.forced_observed_at.lock().unwrap_or_else(|| (self.clock)());
            Ok(probe)
        }
    }

    struct PausedProbeFixture {
        health: Arc<RuntimeModelHealth>,
        binding: ProviderBinding,
        behavior: Arc<parking_lot::Mutex<ProbeBehavior>>,
        probe_delay: Arc<parking_lot::Mutex<Duration>>,
        forced_observed_at: Arc<parking_lot::Mutex<Option<chrono::DateTime<chrono::Utc>>>>,
        clock_offset: Arc<parking_lot::Mutex<chrono::Duration>>,
        probed_at: Arc<parking_lot::Mutex<Vec<chrono::DateTime<chrono::Utc>>>>,
        probe_started: Arc<tokio::sync::Notify>,
        base_utc: chrono::DateTime<chrono::Utc>,
    }

    fn paused_probe_fixture(store: Arc<Store>, initial_behavior: ProbeBehavior) -> Result<PausedProbeFixture> {
        let base_utc = chrono::DateTime::parse_from_rfc3339("2027-01-01T12:00:00Z")?
            .with_timezone(&chrono::Utc);
        let base_instant = tokio::time::Instant::now();
        let clock_offset = Arc::new(parking_lot::Mutex::new(chrono::Duration::zero()));
        let offset_for_clock = Arc::clone(&clock_offset);
        let clock: HealthClock = Arc::new(move || {
            let elapsed = tokio::time::Instant::now().saturating_duration_since(base_instant);
            base_utc
                + chrono::Duration::from_std(elapsed).unwrap_or(chrono::Duration::MAX)
                + *offset_for_clock.lock()
        });
        let profile = shenko_broker::profile::native_backends::vllm(
            "http://127.0.0.1:8000",
            "fixture-model",
            "fixture-domain",
        );
        let behavior = Arc::new(parking_lot::Mutex::new(initial_behavior));
        let probe_delay = Arc::new(parking_lot::Mutex::new(Duration::ZERO));
        let forced_observed_at = Arc::new(parking_lot::Mutex::new(None));
        let probed_at = Arc::new(parking_lot::Mutex::new(Vec::new()));
        let probe_started = Arc::new(tokio::sync::Notify::new());
        let runtime = Arc::new(TestProbeRuntime {
            profile,
            behavior: Arc::clone(&behavior),
            probe_delay: Arc::clone(&probe_delay),
            probed_at: Arc::clone(&probed_at),
            probe_started: Arc::clone(&probe_started),
            clock: Arc::clone(&clock),
        });
        let (_broker, handle) = Broker::configured_runtime(Some(runtime))?;
        let binding = handle.binding().clone();
        let model_profile = shenko_seed::ModelProfile {
            provider: Some("fixture".into()),
            model: Some("fixture-model".into()),
            configured: true,
            capacity: shenko_seed::ModelCapacity::Unprobed,
        };
        let profile_digest = Digest::blake3(&serde_json::to_vec(&model_profile)?);
        let binding_digest = Digest::blake3(&serde_json::to_vec(&(profile_digest.clone(), &Some(binding.clone())))?);
        let (monitor_wake, _) = tokio::sync::watch::channel(0_u64);
        let prober: Arc<dyn MetadataProber> = Arc::new(TestMetadataProber {
            handle,
            clock: Arc::clone(&clock),
            forced_observed_at: Arc::clone(&forced_observed_at),
        });
        let health = Arc::new(RuntimeModelHealth {
            store,
            profile_digest,
            binding: Some(binding.clone()),
            binding_digest,
            observation_head: parking_lot::Mutex::new(None),
            last_probe: parking_lot::Mutex::new(None),
            probe: Some(prober),
            eligibility: Arc::new(parking_lot::RwLock::new(ModelEligibility::default())),
            changed: tokio::sync::Notify::new(),
            monitor_wake,
            retry_floor: parking_lot::Mutex::new(None),
            clock,
        });
        health.retain_probe(
            BindingUsability::Available,
            base_utc,
            &serde_json::json!({"models": ["fixture-model"]}),
        )?;
        Ok(PausedProbeFixture {
            health,
            binding,
            behavior,
            probe_delay,
            forced_observed_at,
            clock_offset,
            probed_at,
            probe_started,
            base_utc,
        })
    }

    fn unavailable_inference(binding: &ProviderBinding) -> InferenceResult {
        InferenceResult {
            request_id: EntityId::new(),
            status: InferenceStatus::Unavailable,
            response: None,
            effective: EffectiveInference {
                provider_binding: binding.clone(),
                profile_id: binding.profile_id().into(),
                profile_revision: binding.profile_revision(),
                api_version: binding.api_version().map(str::to_owned),
                max_tokens: None,
                native_options: BTreeMap::new(),
            },
            termination: TerminationEvidence {
                kind: TerminationKind::NeverDispatched,
                stop_reason: None,
                max_tokens: None,
                output_tokens: None,
                length: false,
            },
            purpose: RequestPurpose::Subject,
            stream: None,
            quota_headers: Vec::new(),
        }
    }

    fn utc_rfc3339(ts: chrono::DateTime<chrono::Utc>) -> String {
        ts.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)
    }

    async fn settle_paused_tasks() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    #[test]
    fn an_unchanged_probe_renews_only_after_its_window() -> Result<()> {
        let directory = std::env::temp_dir().join(format!("shenko-model-health-{}", EntityId::new()));
        std::fs::create_dir_all(&directory)?;
        let store = Arc::new(Store::open(directory.join("shenko.db"), directory.join("cas"))?);
        let health = tokio::runtime::Builder::new_current_thread().build()?.block_on(initial_probe(
            &shenko_seed::ModelProfile { provider: None, model: None, configured: false,
                capacity: shenko_seed::ModelCapacity::Blocked },
            store, &CancellationToken::new(), None))?;
        let head = || health.observation_head.lock().clone();
        let probe = |outcome, observation: serde_json::Value| -> Result<bool> {
            let before = head();
            health.retain_probe(outcome, chrono::Utc::now(), &observation)?;
            Ok(head() != before)
        };
        let listing = |at: i64| serde_json::json!({"observed_at": at, "models": ["m"]});
        // A first and a changed observation are retained; an identical one at
        // a later time is not, while it could only renew a recent proof.
        assert!(probe(BindingUsability::Unknown, serde_json::json!({"probe_error": "a"}))?);
        assert!(!probe(BindingUsability::Unknown, serde_json::json!({"probe_error": "a"}))?);
        assert!(probe(BindingUsability::Available, listing(1))?);
        assert!(!probe(BindingUsability::Available, listing(2))?);
        // A refusal is always counted, including the repeat that withdraws.
        assert!(probe(BindingUsability::Unavailable, listing(3))?);
        assert!(probe(BindingUsability::Unavailable, listing(4))?);
        // Recovery after a withdrawal is not a mere renewal.
        assert!(probe(BindingUsability::Available, listing(5))?);
        // Past the renewal window the same observation is retained again.
        if let Some((_, retained_at)) = health.last_probe.lock().as_mut() {
            *retained_at -= chrono::Duration::minutes(UNCHANGED_PROBE_RENEWAL_MINUTES);
        }
        assert!(probe(BindingUsability::Available, listing(6))?);
        drop(health);
        std::fs::remove_dir_all(&directory)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn blocked_generation_failures_probe_at_next_recovery_probe_after_and_resume_subject() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-recovery-probe-resume-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: dir.clone(),
            ..Default::default()
        })
        .prepare(store.ledger.ledger_id())?;
        let agent = crate::runtime_bootstrap::bootstrap_genesis(
            &store,
            None,
            &home.manifest,
            &shenko_seed::ModelProfile::from_env(),
        )?;
        let fixture = paused_probe_fixture(Arc::clone(&store), ProbeBehavior::Available)?;
        let cancel = CancellationToken::new();
        let monitor = fixture.health.spawn_monitor(cancel.clone());
        let runtime_id = EntityId::new();
        let live = Arc::new(shenko_ui::ws::LiveStatus::new());
        let policies = Arc::new(shenko_context_policy::PolicyRegistry::with_ledger(Default::default()));
        let (incarnation_tx, mut incarnation_rx) = tokio::sync::mpsc::unbounded_channel::<usize>();
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let health_for_loop = Arc::clone(&fixture.health);
        let binding_for_loop = fixture.binding.clone();
        let stop_on_resume = cancel.clone();

        // Offset by 5s from startup so next_recovery_probe_after (T0+35s) does
        // not coincide with the original routine 30s tick (T0+30s).
        settle_paused_tasks().await;
        tokio::time::advance(Duration::from_secs(5)).await;
        settle_paused_tasks().await;

        let supervisor = tokio::spawn(crate::runtime_subject::supervise(
            move || {
                let n = attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let _ = incarnation_tx.send(n);
                if n == 1 {
                    // Simulate two consecutive INFERENCE_PROVIDER_UNAVAILABLE receipts.
                    let _ = health_for_loop.observe(&binding_for_loop, &unavailable_inference(&binding_for_loop));
                    let _ = health_for_loop.observe(&binding_for_loop, &unavailable_inference(&binding_for_loop));
                    return Err(shenko_types::authority::model_evidence_fenced("generation unavailable x2"));
                }
                stop_on_resume.cancel();
                Err(shenko_types::error::ShenkoError::other("recovered incarnation"))
            },
            Arc::clone(&store),
            agent,
            policies,
            Arc::clone(&live),
            cancel.clone(),
            crate::runtime_subject::ModelGate::new(Arc::clone(&fixture.health), runtime_id),
        ));

        assert_eq!(incarnation_rx.recv().await, Some(1));
        settle_paused_tasks().await;

        assert!(!fixture.health.is_eligible(runtime_id));
        let blocked = live
            .subject_blocked_state()
            .expect("subject must enter blocked state after 2 generation failures");
        let expected_due = utc_rfc3339(fixture.base_utc + chrono::Duration::seconds(35));
        assert_eq!(blocked.kind, "model_unavailable");
        assert_eq!(blocked.generation_failures, Some(2));
        assert_eq!(blocked.next_recovery_probe_after.as_deref(), Some(expected_due.as_str()));
        assert_eq!(blocked.retry_after.as_deref(), Some(expected_due.as_str()));

        // Advance 29s (to T0+34s, past the old T0+30s routine tick): still in
        // cooldown, so no premature probe and still blocked.
        tokio::time::advance(Duration::from_secs(29)).await;
        settle_paused_tasks().await;
        assert!(fixture.probed_at.lock().is_empty(), "must not probe before next_recovery_probe_after");
        assert!(!fixture.health.is_eligible(runtime_id));
        assert!(incarnation_rx.try_recv().is_err());

        // Advance 1s to exact next_recovery_probe_after (T0+35s): monitor probes,
        // opens half_open_until, clears blocked state, and resumes subject loop.
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        assert_eq!(
            *fixture.probed_at.lock(),
            vec![fixture.base_utc + chrono::Duration::seconds(35)]
        );
        assert!(fixture.health.is_eligible(runtime_id));
        let facts = fixture.health.eligibility().read().evidence_facts_at(fixture.health.now());
        let expected_half_open = utc_rfc3339(
            fixture.base_utc + chrono::Duration::seconds(35) + chrono::Duration::minutes(5),
        );
        assert_eq!(facts["half_open_until"].as_str(), Some(expected_half_open.as_str()));
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), incarnation_rx.recv()).await?,
            Some(2),
            "subject loop must resume immediately once recovery probe opens half_open"
        );
        assert!(live.subject_blocked_state().is_none());

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor).await??;
        let _ = tokio::time::timeout(Duration::from_secs(1), supervisor).await??;
        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn failed_recovery_probes_back_off_bounded_and_update_retry_after() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-recovery-probe-backoff-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let fixture = paused_probe_fixture(Arc::clone(&store), ProbeBehavior::Unreachable)?;
        let cancel = CancellationToken::new();
        let monitor = fixture.health.spawn_monitor(cancel.clone());
        let runtime_id = EntityId::new();
        settle_paused_tasks().await;

        fixture.health.observe(&fixture.binding, &unavailable_inference(&fixture.binding))?;
        fixture.health.observe(&fixture.binding, &unavailable_inference(&fixture.binding))?;
        settle_paused_tasks().await;
        assert!(!fixture.health.is_eligible(runtime_id));
        let refusal = fixture.health.refusal(runtime_id).expect("must be refused");
        let t_30 = utc_rfc3339(fixture.base_utc + chrono::Duration::seconds(30));
        assert_eq!(refusal["next_recovery_probe_after"].as_str(), Some(t_30.as_str()));
        assert_eq!(refusal["retry_after"].as_str(), Some(t_30.as_str()));

        // Probe #1 at +30s returns Unknown (transport unreachable) -> backs off +60s to +90s.
        tokio::time::advance(Duration::from_secs(30)).await;
        settle_paused_tasks().await;
        let refusal = fixture.health.refusal(runtime_id).expect("still refused");
        let t_90 = utc_rfc3339(fixture.base_utc + chrono::Duration::seconds(90));
        assert_eq!(refusal["next_recovery_probe_after"].as_str(), Some(t_90.as_str()));
        assert_eq!(refusal["retry_after"].as_str(), Some(t_90.as_str()));

        // Probe #2 at +90s returns Unavailable (HTTP 503) -> backs off +120s to +210s.
        *fixture.behavior.lock() = ProbeBehavior::Http503;
        tokio::time::advance(Duration::from_secs(59)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture.probed_at.lock().len(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        let refusal = fixture.health.refusal(runtime_id).expect("still refused");
        let t_210 = utc_rfc3339(fixture.base_utc + chrono::Duration::seconds(210));
        assert_eq!(refusal["next_recovery_probe_after"].as_str(), Some(t_210.as_str()));
        assert_eq!(refusal["retry_after"].as_str(), Some(t_210.as_str()));

        // Probe #3 at +210s returns Unknown -> capped at +120s to +330s (never 240s).
        *fixture.behavior.lock() = ProbeBehavior::Unreachable;
        tokio::time::advance(Duration::from_secs(119)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture.probed_at.lock().len(), 2);
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        let refusal = fixture.health.refusal(runtime_id).expect("still refused");
        let t_330 = utc_rfc3339(fixture.base_utc + chrono::Duration::seconds(330));
        assert_eq!(refusal["next_recovery_probe_after"].as_str(), Some(t_330.as_str()));
        assert_eq!(refusal["retry_after"].as_str(), Some(t_330.as_str()));

        // Probe #4 at +330s succeeds -> opens half_open immediately.
        *fixture.behavior.lock() = ProbeBehavior::Available;
        tokio::time::advance(Duration::from_secs(120)).await;
        settle_paused_tasks().await;
        assert!(fixture.health.is_eligible(runtime_id));
        assert_eq!(
            *fixture.probed_at.lock(),
            vec![
                fixture.base_utc + chrono::Duration::seconds(30),
                fixture.base_utc + chrono::Duration::seconds(90),
                fixture.base_utc + chrono::Duration::seconds(210),
                fixture.base_utc + chrono::Duration::seconds(330),
            ]
        );

        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor).await??;
        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn recovery_monitor_exits_promptly_on_cancellation_while_sleeping_and_inflight() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-recovery-probe-cancel-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
        let fixture = paused_probe_fixture(Arc::clone(&store), ProbeBehavior::Hang)?;

        // Part A: cancel while sleeping for next_recovery_probe_after.
        fixture.health.observe(&fixture.binding, &unavailable_inference(&fixture.binding))?;
        fixture.health.observe(&fixture.binding, &unavailable_inference(&fixture.binding))?;
        let cancel_sleep = CancellationToken::new();
        let monitor_sleep = fixture.health.spawn_monitor(cancel_sleep.clone());
        settle_paused_tasks().await;
        cancel_sleep.cancel();
        tokio::time::timeout(Duration::from_millis(100), monitor_sleep).await??;
        assert!(fixture.probed_at.lock().is_empty());

        // Part B: cancel while an in-flight probe is hanging (must not wait for PROBE_DEADLINE).
        let cancel_inflight = CancellationToken::new();
        let monitor_inflight = fixture.health.spawn_monitor(cancel_inflight.clone());
        let started = fixture.probe_started.notified();
        tokio::pin!(started);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::time::timeout(Duration::from_secs(1), started).await?;
        assert_eq!(fixture.probed_at.lock().len(), 1);
        cancel_inflight.cancel();
        tokio::time::timeout(Duration::from_millis(100), monitor_inflight).await??;

        drop(store);
        std::fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn clock_put_back_large_and_small_recover_without_stalling_or_spinning() -> Result<()> {
        // Part A: large clock put-back (3 days > CLOCK_PUT_BACK) must not sleep for days.
        let dir_large = std::env::temp_dir().join(format!("shenko-clock-put-back-large-{}", EntityId::new()));
        std::fs::create_dir_all(&dir_large)?;
        let store_large = Arc::new(Store::open(dir_large.join("shenko.db"), dir_large.join("cas"))?);
        let fixture_large = paused_probe_fixture(Arc::clone(&store_large), ProbeBehavior::Available)?;
        let runtime_id = EntityId::new();
        fixture_large.health.observe(&fixture_large.binding, &unavailable_inference(&fixture_large.binding))?;
        fixture_large.health.observe(&fixture_large.binding, &unavailable_inference(&fixture_large.binding))?;
        assert!(!fixture_large.health.is_eligible(runtime_id));
        *fixture_large.clock_offset.lock() = -chrono::Duration::days(3);
        let now_past = fixture_large.health.now();
        assert_eq!(
            fixture_large.health.eligibility().read().recovery_probe_schedule_at(now_past),
            RecoveryProbeSchedule::RecoveryAt(now_past)
        );
        let cancel_large = CancellationToken::new();
        let monitor_large = fixture_large.health.spawn_monitor(cancel_large.clone());
        settle_paused_tasks().await;
        assert_eq!(
            fixture_large.probed_at.lock().len(),
            1,
            "large clock put-back must trigger an immediate recovery probe instead of sleeping 3 days"
        );
        assert!(fixture_large.health.is_eligible(runtime_id));
        cancel_large.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor_large).await??;
        drop(store_large);
        std::fs::remove_dir_all(&dir_large)?;

        // Part B: small clock put-back (2 min < CLOCK_PUT_BACK) must enforce a 30s floor
        // without spinning upstream or SQLite, and recover once wall clock catches up.
        let dir_small = std::env::temp_dir().join(format!("shenko-clock-put-back-small-{}", EntityId::new()));
        std::fs::create_dir_all(&dir_small)?;
        let store_small = Arc::new(Store::open(dir_small.join("shenko.db"), dir_small.join("cas"))?);
        let fixture_small = paused_probe_fixture(Arc::clone(&store_small), ProbeBehavior::Available)?;
        *fixture_small.clock_offset.lock() = -chrono::Duration::minutes(2);
        let t_back = fixture_small.health.now();
        assert!(!fixture_small.health.is_eligible(runtime_id));
        let cancel_small = CancellationToken::new();
        let monitor_small = fixture_small.health.spawn_monitor(cancel_small.clone());
        settle_paused_tasks().await;
        assert_eq!(fixture_small.probed_at.lock().len(), 1);
        let refusal = fixture_small
            .health
            .refusal(runtime_id)
            .expect("small clock put-back remains ineligible until clock catches up");
        let expected_floor = utc_rfc3339(t_back + chrono::Duration::seconds(30));
        assert_eq!(refusal["next_recovery_probe_after"].as_str(), Some(expected_floor.as_str()));
        assert_eq!(refusal["retry_after"].as_str(), Some(expected_floor.as_str()));

        // Advancing 29s must not trigger any spin-loop probes.
        tokio::time::advance(Duration::from_secs(29)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture_small.probed_at.lock().len(), 1);

        // Advancing 1s (+30s) probes once more, still bounded.
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture_small.probed_at.lock().len(), 2);

        // Advancing remaining 90s in 30s steps brings wall clock back to T0 -> recovers cleanly.
        for _ in 0..3 {
            tokio::time::advance(Duration::from_secs(30)).await;
            settle_paused_tasks().await;
        }
        assert!(fixture_small.health.is_eligible(runtime_id));
        assert!(
            fixture_small.probed_at.lock().len() <= 6,
            "probes during 2m small clock put-back must stay bounded, got {}",
            fixture_small.probed_at.lock().len()
        );

        cancel_small.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor_small).await??;
        drop(store_small);
        std::fs::remove_dir_all(&dir_small)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn monitor_guards_cooldown_preserves_probe_timestamp_fixed_cadence_and_store_floor() -> Result<()> {
        let runtime_id = EntityId::new();

        // Part A (Finding #4): simultaneous routine tick + newly established cooldown must NOT probe early.
        let dir_race = std::env::temp_dir().join(format!("shenko-monitor-race-{}", EntityId::new()));
        std::fs::create_dir_all(&dir_race)?;
        let store_race = Arc::new(Store::open(dir_race.join("shenko.db"), dir_race.join("cas"))?);
        let fixture_race = paused_probe_fixture(Arc::clone(&store_race), ProbeBehavior::Available)?;
        let cancel_race = CancellationToken::new();
        let monitor_race = fixture_race.health.spawn_monitor(cancel_race.clone());
        settle_paused_tasks().await;
        tokio::time::advance(Duration::from_secs(29)).await;
        settle_paused_tasks().await;
        // Establish 30s cooldown at T0+29s (due T0+59s) and immediately advance 1s onto the old T0+30s routine tick.
        fixture_race.health.observe(&fixture_race.binding, &unavailable_inference(&fixture_race.binding))?;
        fixture_race.health.observe(&fixture_race.binding, &unavailable_inference(&fixture_race.binding))?;
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        assert!(
            fixture_race.probed_at.lock().is_empty(),
            "routine tick coinciding with fresh cooldown must not probe before next_recovery_probe_after"
        );
        tokio::time::advance(Duration::from_secs(28)).await;
        settle_paused_tasks().await;
        assert!(fixture_race.probed_at.lock().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        assert_eq!(
            *fixture_race.probed_at.lock(),
            vec![fixture_race.base_utc + chrono::Duration::seconds(59)]
        );
        assert!(fixture_race.health.is_eligible(runtime_id));
        cancel_race.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor_race).await??;
        drop(store_race);
        std::fs::remove_dir_all(&dir_race)?;

        // Part B (Finding #7): `probe_once` must preserve `probe.observed_at` and never promote an in-cooldown response.
        let dir_ts = std::env::temp_dir().join(format!("shenko-monitor-ts-{}", EntityId::new()));
        std::fs::create_dir_all(&dir_ts)?;
        let store_ts = Arc::new(Store::open(dir_ts.join("shenko.db"), dir_ts.join("cas"))?);
        let fixture_ts = paused_probe_fixture(Arc::clone(&store_ts), ProbeBehavior::Available)?;
        fixture_ts.health.observe(&fixture_ts.binding, &unavailable_inference(&fixture_ts.binding))?;
        fixture_ts.health.observe(&fixture_ts.binding, &unavailable_inference(&fixture_ts.binding))?;
        *fixture_ts.forced_observed_at.lock() = Some(fixture_ts.base_utc + chrono::Duration::seconds(25));
        tokio::time::advance(Duration::from_secs(30)).await;
        let cancel_ts = CancellationToken::new();
        fixture_ts.health.probe_once(&cancel_ts).await;
        assert!(
            !fixture_ts.health.is_eligible(runtime_id),
            "in-cooldown probe.observed_at must not be promoted to post-cooldown self.now()"
        );
        *fixture_ts.forced_observed_at.lock() = None;
        fixture_ts.health.probe_once(&cancel_ts).await;
        assert!(fixture_ts.health.is_eligible(runtime_id));
        drop(store_ts);
        std::fs::remove_dir_all(&dir_ts)?;

        // Part C (Finding #8): slow routine probe (14s) must keep fixed 30s cadence instead of drifting to 44s.
        let dir_cadence = std::env::temp_dir().join(format!("shenko-monitor-cadence-{}", EntityId::new()));
        std::fs::create_dir_all(&dir_cadence)?;
        let store_cadence = Arc::new(Store::open(dir_cadence.join("shenko.db"), dir_cadence.join("cas"))?);
        let fixture_cadence = paused_probe_fixture(Arc::clone(&store_cadence), ProbeBehavior::Available)?;
        *fixture_cadence.probe_delay.lock() = Duration::from_secs(14);
        let cancel_cadence = CancellationToken::new();
        let monitor_cadence = fixture_cadence.health.spawn_monitor(cancel_cadence.clone());
        settle_paused_tasks().await;
        tokio::time::advance(Duration::from_secs(30)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture_cadence.probed_at.lock().len(), 1);
        tokio::time::advance(Duration::from_secs(14)).await;
        settle_paused_tasks().await;
        tokio::time::advance(Duration::from_secs(15)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture_cadence.probed_at.lock().len(), 1);
        tokio::time::advance(Duration::from_secs(1)).await;
        settle_paused_tasks().await;
        assert_eq!(
            *fixture_cadence.probed_at.lock(),
            vec![
                fixture_cadence.base_utc + chrono::Duration::seconds(30),
                fixture_cadence.base_utc + chrono::Duration::seconds(60),
            ],
            "routine probes must keep a fixed 30s grid even when a probe takes 14s"
        );
        cancel_cadence.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor_cadence).await??;
        drop(store_cadence);
        std::fs::remove_dir_all(&dir_cadence)?;

        // Part D (Finding #9): local store write failure must surface min_retry_at floor in refusal()
        // and notify wait_for_change() without granting eligibility or spinning.
        let dir_floor = std::env::temp_dir().join(format!("shenko-monitor-floor-{}", EntityId::new()));
        std::fs::create_dir_all(&dir_floor)?;
        let store_floor = Arc::new(Store::open(dir_floor.join("shenko.db"), dir_floor.join("cas"))?);
        let fixture_floor = paused_probe_fixture(Arc::clone(&store_floor), ProbeBehavior::Available)?;
        fixture_floor.health.observe(&fixture_floor.binding, &unavailable_inference(&fixture_floor.binding))?;
        fixture_floor.health.observe(&fixture_floor.binding, &unavailable_inference(&fixture_floor.binding))?;
        rusqlite::Connection::open(dir_floor.join("shenko.db"))?.execute_batch(
            "CREATE TRIGGER deny_recovery_probe BEFORE INSERT ON local_model_health BEGIN SELECT RAISE(ABORT,'write failed'); END;",
        )?;
        let cancel_floor = CancellationToken::new();
        let monitor_floor = fixture_floor.health.spawn_monitor(cancel_floor.clone());
        settle_paused_tasks().await;
        // Consume the stored permit from the prior generation failure so the
        // wait below proves `set_retry_floor` itself wakes blocked consumers.
        fixture_floor.health.wait_for_change().await;
        let notified = fixture_floor.health.wait_for_change();
        tokio::pin!(notified);
        tokio::time::advance(Duration::from_secs(30)).await;
        tokio::time::timeout(Duration::from_secs(1), notified).await?;
        settle_paused_tasks().await;
        assert!(!fixture_floor.health.is_eligible(runtime_id));
        let refusal = fixture_floor.health.refusal(runtime_id).expect("must remain refused on store error");
        let expected_floor = utc_rfc3339(fixture_floor.base_utc + chrono::Duration::seconds(60));
        assert_eq!(refusal["next_recovery_probe_after"].as_str(), Some(expected_floor.as_str()));
        assert_eq!(refusal["retry_after"].as_str(), Some(expected_floor.as_str()));
        tokio::time::advance(Duration::from_secs(29)).await;
        settle_paused_tasks().await;
        assert_eq!(fixture_floor.probed_at.lock().len(), 1);
        cancel_floor.cancel();
        tokio::time::timeout(Duration::from_secs(1), monitor_floor).await??;
        drop(store_floor);
        std::fs::remove_dir_all(&dir_floor)?;

        Ok(())
    }
}
