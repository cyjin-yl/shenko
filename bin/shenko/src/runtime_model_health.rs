//! Actual configured-model observations shared by candidacy and inference
//! admission. Resident heartbeats never renew this proof, and read-only
//! metadata probes never masquerade as completed model generations.
use std::{sync::Arc, time::Duration};

use anyhow::{Result, ensure};
use shenko_broker::{BindingUsability, InferenceHealthObserver, inference_usability};
use shenko_broker::broker::{Broker, BrokerHandle};
use shenko_broker::request::{InferenceResult, ProviderBinding};
use shenko_node::{ModelEligibility, ModelUsabilityEvidence, ModelUsabilityOutcome, ModelUsabilitySource};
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
    probe: Option<BrokerHandle>,
    eligibility: Arc<parking_lot::RwLock<ModelEligibility>>,
    changed: tokio::sync::Notify,
}

impl RuntimeModelHealth {
    pub(crate) fn eligibility(&self) -> Arc<parking_lot::RwLock<ModelEligibility>> {
        Arc::clone(&self.eligibility)
    }

    pub(crate) fn is_eligible(&self, runtime_id: EntityId) -> bool {
        self.eligibility.read().candidate(runtime_id, &self.profile_digest, None).is_some()
    }

    pub(crate) fn restoration_evidence(&self, runtime_id: EntityId) -> Option<Digest> {
        self.eligibility.read().candidate(runtime_id, &self.profile_digest, None)?.usability
            .map(|evidence| evidence.evidence_digest)
    }

    pub(crate) fn refusal(&self, runtime_id: EntityId) -> Option<serde_json::Value> {
        let eligibility = self.eligibility.read();
        let now = chrono::Utc::now();
        eligibility.candidate_at(runtime_id, &self.profile_digest, None, now).is_none()
            .then(|| eligibility.evidence_facts_at(now))
    }

    pub(crate) async fn wait_for_change(&self) {
        self.changed.notified().await;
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
                self.changed.notify_waiters();
                self.changed.notify_one();
            }
            return Err(error.into());
        }
        *head = Some(snapshot);
        *self.eligibility.write() = next;
        self.changed.notify_waiters();
        self.changed.notify_one(); // Retain one notification across check/wait races.
        Ok(())
    }

    /// Retain a metadata probe unless it repeats the last retained one and
    /// retaining it could only renew a still-recent proof. An `Unknown`
    /// probe never renews or shortens evidence, and a settled `Available`
    /// one only renews it; `Unavailable` always counts toward the failure
    /// threshold, and any change in the observation is retained at once.
    fn retain_probe<T: serde::Serialize>(&self, outcome: BindingUsability,
        observed_at: chrono::DateTime<chrono::Utc>, observation: &T) -> Result<()> {
        let mut timeless = serde_json::to_value(observation)?;
        if let Some(fields) = timeless.as_object_mut() { fields.remove("observed_at"); }
        let signature = Digest::blake3(&serde_json::to_vec(&(outcome, timeless))?);
        let now = chrono::Utc::now();
        let repeats = self.last_probe.lock().as_ref().is_some_and(|(previous, retained_at)| {
            *previous == signature
                && now < *retained_at + chrono::Duration::minutes(UNCHANGED_PROBE_RENEWAL_MINUTES)
        });
        let renews_only = match outcome {
            BindingUsability::Unknown => true,
            BindingUsability::Available => self.eligibility.read().is_settled_available_at(now),
            BindingUsability::Unavailable | BindingUsability::BindingRejected => false,
        };
        if repeats && renews_only { return Ok(()); }
        self.retain(outcome, ModelUsabilitySource::CapabilityProbe, observed_at, observation)?;
        *self.last_probe.lock() = Some((signature, now));
        Ok(())
    }

    async fn probe_once(&self, cancel: &CancellationToken) {
        let Some(handle) = &self.probe else { return; };
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return,
            _completed_probe = tokio::time::timeout(PROBE_DEADLINE, handle.probe_binding(shenko_broker::ProbeScope::ModelMetadata)) => _completed_probe,
        };
        let observed = match result {
            Ok(Ok(probe)) => self.retain_probe(probe.usability, probe.observed_at, &probe),
            Ok(Err(error)) => self.retain_probe(BindingUsability::Unknown, chrono::Utc::now(),
                &serde_json::json!({"probe_error":format!("{error:#}"),"generation_started":false})),
            Err(_) => self.retain_probe(BindingUsability::Unknown, chrono::Utc::now(),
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
    pub(crate) fn spawn_monitor(self: &Arc<Self>, cancel: CancellationToken) -> tokio::task::JoinHandle<()> {
        let health = Arc::clone(self);
        tokio::spawn(async move {
            let probed = health.last_probe.lock().is_some();
            let first = tokio::time::Instant::now() + if probed { PROBE_INTERVAL } else { Duration::ZERO };
            let mut interval = tokio::time::interval_at(first, PROBE_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => break,
                    _ = interval.tick() => health.probe_once(&cancel).await,
                }
            }
        })
    }
}

impl InferenceHealthObserver for RuntimeModelHealth {
    fn observe(&self, binding: &ProviderBinding, result: &InferenceResult) -> Result<()> {
        if self.binding.as_ref() != Some(binding) { return Ok(()); }
        self.retain(inference_usability(result), ModelUsabilitySource::Inference { request_id: result.request_id },
            chrono::Utc::now(), result)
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
        Ok((head, state)) => (head, state, probe),
        Err(error) => {
            // Unreadable prior health is a recovery debt, never permission to
            // erase a refusal by probing a separately authorized metadata API.
            construction_error = Some(format!("retained model health unreadable: {error}"));
            (None, ModelEligibility::default(), None)
        }
    };
    let health = Arc::new(RuntimeModelHealth {
        store, profile_digest, binding, binding_digest,
        observation_head: parking_lot::Mutex::new(observation_head), probe,
        last_probe: parking_lot::Mutex::new(None),
        eligibility: Arc::new(parking_lot::RwLock::new(eligibility)),
        changed: tokio::sync::Notify::new(),
    });
    if let Some(error) = construction_error {
        if let Err(retain_error) = health.retain(BindingUsability::Unknown, ModelUsabilitySource::CapabilityProbe,
            chrono::Utc::now(), &serde_json::json!({"configuration_error":error,"generation_started":false})) {
            tracing::warn!(%retain_error, "invalid model configuration remains ineligible without a retained diagnostic");
        }
    } else if profile.configured && !health.eligibility.read().is_settled_available_at(chrono::Utc::now()) {
        // A proof from before the restart that still holds is as good as it
        // was then; the monitor asks again at once instead of the start.
        health.probe_once(cancel).await;
    }
    Ok(health)
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
