//! Availability-component agreement, separate from the global control log.
//!
//! A component requires the exact observed member set to acknowledge one
//! coordinator. The set never replaces the configured global electorate.
//! Changing a local component promise fences its former branch immediately;
//! other nodes learn that change through authenticated confirmation/recovery.
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use shenko_types::{ids::EntityId, object::Digest};
use std::{collections::BTreeSet, time::{Duration, Instant}};

use crate::{Identity, Node, digest, election, meta, set, text};

#[derive(Debug)]
pub struct ComponentUnavailable(pub String);
impl std::fmt::Display for ComponentUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "component agreement unavailable: {}", self.0)
    }
}
impl std::error::Error for ComponentUnavailable {}

fn available(condition: bool, reason: &str) -> Result<()> {
    if !condition {
        return Err(ComponentUnavailable(reason.into()).into());
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentPreference {
    /// A supplied comparison of actual model evidence, not a parameter-count
    /// or operating-system ranking invented by the election mechanism.
    pub rank: i64,
    pub model_evidence: Digest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentCandidate {
    pub runtime_id: EntityId,
    pub profile_digest: Digest,
    /// None means no comparative intelligence evidence is available. Equal
    /// or unknown preferences use Node identity only as a coordination tie.
    pub preference: Option<ComponentPreference>,
    /// Actual binding observation, independent of the resident-process pulse.
    /// Old retained certificates remain readable; absence is never fresh
    /// eligibility for a running installation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usability: Option<ModelUsabilityEvidence>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ModelUsabilitySource {
    /// A read-only observation of this exact configured provider/model. This
    /// is reachability/capability evidence, not a successful generation.
    CapabilityProbe,
    Inference { request_id: EntityId },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelUsabilityEvidence {
    pub evidence_digest: Digest,
    pub source: ModelUsabilitySource,
    pub observed_at: chrono::DateTime<chrono::Utc>,
    pub valid_until: chrono::DateTime<chrono::Utc>,
}

impl ModelUsabilityEvidence {
    pub fn is_fresh_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.observed_at <= now && now < self.valid_until
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelUsabilityOutcome {
    Available,
    Unavailable,
    /// A real generation explicitly rejected this binding's authorization or
    /// model route (401/403/404). Metadata access cannot reverse that fact.
    BindingRejected,
    Unknown,
}

const CLOCK_PUT_BACK: chrono::TimeDelta = chrono::TimeDelta::minutes(5);
/// Initial cooldown before the first read-only recovery probe after model
/// eligibility is withdrawn.
pub const RECOVERY_PROBE_BASE_SECS: i64 = 30;
/// Upper bound on backoff between repeated failed read-only recovery probes
/// while blocked (`30s -> 60s -> 120s` capped).
pub const RECOVERY_PROBE_MAX_SECS: i64 = 120;

fn recovery_probe_backoff_secs(failed_probes: u32) -> i64 {
    let shift = failed_probes.min(3);
    RECOVERY_PROBE_BASE_SECS
        .saturating_mul(1_i64 << shift)
        .min(RECOVERY_PROBE_MAX_SECS)
}

/// Scheduling directive for the background model-health monitor derived
/// directly from `ModelEligibility` state at a given timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoveryProbeSchedule {
    /// Normal periodic monitoring cadence (eligible, or hard-rejected by
    /// `generation_blocked` where a metadata probe cannot clear the refusal).
    Routine,
    /// Blocked awaiting a read-only recovery probe at or after this timestamp.
    RecoveryAt(chrono::DateTime<chrono::Utc>),
    /// Eligible inside a finite `half_open_until` window; re-evaluate when
    /// `until` elapses so the next recovery probe runs at `next_recovery_probe_after`.
    HalfOpenUntil(chrono::DateTime<chrono::Utc>),
}

/// Local, binding-specific eligibility. A heartbeat never renews evidence.
/// Unknown preserves the original expiry. Metadata and generation failures
/// have separate histories: seeing a model in /models cannot prove that this
/// credential may generate, or erase actual generation failures.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelEligibility {
    profile_digest: Option<Digest>,
    evidence: Option<ModelUsabilityEvidence>,
    last_observed_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    last_capability_at: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    last_generation_at: Option<chrono::DateTime<chrono::Utc>>,
    capability_failures: u32,
    generation_failures: u32,
    generation_blocked: bool,
    /// Process-local count of consecutive due recovery probes that still could
    /// not establish reachability while blocked. Drives bounded backoff
    /// (`30s -> 60s -> 120s`) without altering schema-version-1 JSON on disk
    /// so rolling back to an older binary with `deny_unknown_fields` succeeds.
    #[serde(skip)]
    recovery_probe_failures: u32,
    /// A metadata-backed recovery window is finite and never renewed by
    /// repeated probes. It is permission for bounded new work, not a claim
    /// that generation succeeded or an instruction to replay unknown debt.
    #[serde(default)]
    half_open_until: Option<chrono::DateTime<chrono::Utc>>,
    #[serde(default)]
    next_recovery_probe_after: Option<chrono::DateTime<chrono::Utc>>,
    retry_after: Option<chrono::DateTime<chrono::Utc>>,
}

impl ModelEligibility {
    /// Public diagnostics without the observation body or binding identifiers.
    pub fn evidence_facts_at(&self, now: chrono::DateTime<chrono::Utc>) -> serde_json::Value {
        let effective_retry_after = if self.half_open_until.is_some_and(|until| now < until) {
            self.retry_after
        } else {
            self.retry_after.max(self.next_recovery_probe_after)
        };
        serde_json::json!({
            "evidence_present": self.evidence.is_some(),
            "evidence_fresh": self.evidence.as_ref().is_some_and(|e| e.is_fresh_at(now)),
            "generation_failures": self.generation_failures,
            "generation_blocked": self.generation_blocked,
            "half_open_until": self.half_open_until,
            "next_recovery_probe_after": self.next_recovery_probe_after,
            "retry_after": effective_retry_after,
        })
    }

    fn clock_was_put_back_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        let max_legitimate_ahead = if self.half_open_until.is_some_and(|until| now < until) {
            chrono::Duration::minutes(5) + chrono::Duration::seconds(RECOVERY_PROBE_BASE_SECS)
        } else {
            CLOCK_PUT_BACK
        };
        self.last_observed_at
            .is_some_and(|last| last - now > CLOCK_PUT_BACK)
            || self
                .next_recovery_probe_after
                .max(self.retry_after)
                .is_some_and(|after| after - now > max_legitimate_ahead)
    }

    pub fn recovery_probe_schedule_at(
        &self,
        now: chrono::DateTime<chrono::Utc>,
    ) -> RecoveryProbeSchedule {
        if self.generation_blocked {
            return RecoveryProbeSchedule::Routine;
        }
        // A clock put back by more than CLOCK_PUT_BACK leaves persisted times
        // in the future. Do not trust those stale deadlines before `observe()`
        // gets a chance to reset them; allow an immediate recovery probe.
        if self.clock_was_put_back_at(now) {
            return RecoveryProbeSchedule::RecoveryAt(now);
        }
        if let Some(until) = self.half_open_until
            && now < until
        {
            return RecoveryProbeSchedule::HalfOpenUntil(until);
        }
        let needs_recovery = self.generation_failures >= 2
            || self.capability_failures >= 2
            || (self.generation_failures > 0
                && self.evidence.as_ref().is_none_or(|prior| !prior.is_fresh_at(now)))
            || self.evidence.as_ref().is_some_and(|prior| !prior.is_fresh_at(now))
            || (self.evidence.is_none()
                && (self.next_recovery_probe_after.is_some() || self.retry_after.is_some()));
        if needs_recovery {
            let due = self
                .next_recovery_probe_after
                .max(self.retry_after)
                .unwrap_or(now);
            return RecoveryProbeSchedule::RecoveryAt(due);
        }
        RecoveryProbeSchedule::Routine
    }

    pub fn is_recovery_probe_due_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        matches!(
            self.recovery_probe_schedule_at(now),
            RecoveryProbeSchedule::RecoveryAt(due) if now >= due
        )
    }

    fn advance_recovery_probe_backoff(&mut self, observed_at: chrono::DateTime<chrono::Utc>) {
        let backoff_secs = if self.next_recovery_probe_after.is_some() || self.retry_after.is_some() {
            self.recovery_probe_failures = self.recovery_probe_failures.saturating_add(1);
            recovery_probe_backoff_secs(self.recovery_probe_failures)
        } else {
            self.recovery_probe_failures = 0;
            recovery_probe_backoff_secs(0)
        };
        let next_at = observed_at + chrono::Duration::seconds(backoff_secs);
        self.next_recovery_probe_after = Some(next_at);
        self.retry_after = Some(next_at);
    }

    pub fn observe(
        &mut self, profile_digest: Digest, outcome: ModelUsabilityOutcome,
        evidence: ModelUsabilityEvidence,
    ) -> Result<()> {
        ensure!(evidence.valid_until > evidence.observed_at
            && evidence.valid_until.signed_duration_since(evidence.observed_at)
                <= chrono::Duration::hours(24), "invalid model usability observation window");
        let generation = matches!(&evidence.source, ModelUsabilitySource::Inference { .. });
        ensure!(outcome != ModelUsabilityOutcome::BindingRejected || generation,
            "only an actual inference refusal can reject generation binding");
        if self.profile_digest.as_ref() != Some(&profile_digest) {
            *self = Self { profile_digest: Some(profile_digest), ..Self::default() };
        }
        // A later metadata response does not supersede a generation fact
        // whose callback was delayed. Unknown does not advance a definitive
        // watermark either. Within generation, newer conclusive evidence wins;
        // a newer generation also supersedes an older metadata observation.
        // A callback can be late by one request, never by this much: the clock
        // was put back. Times from before that say nothing about now, and
        // waiting for them to pass could take days.
        if self.last_observed_at.is_some_and(|last| last - evidence.observed_at > CLOCK_PUT_BACK) {
            self.last_observed_at = None;
            self.last_capability_at = None;
            self.last_generation_at = None;
            self.recovery_probe_failures = 0;
            self.half_open_until = None;
            self.next_recovery_probe_after = None;
            self.retry_after = None;
        }
        let last = if generation { self.last_generation_at }
            else { self.last_capability_at.max(self.last_generation_at) };
        if last.is_some_and(|last| evidence.observed_at < last) { return Ok(()); }
        self.last_observed_at = self.last_observed_at.max(Some(evidence.observed_at));
        if outcome == ModelUsabilityOutcome::Unknown {
            if !generation && self.is_recovery_probe_due_at(evidence.observed_at) {
                self.advance_recovery_probe_backoff(evidence.observed_at);
            }
            return Ok(());
        }
        if generation { self.last_generation_at = Some(evidence.observed_at); }
        else { self.last_capability_at = Some(evidence.observed_at); }
        match outcome {
            ModelUsabilityOutcome::Available if generation => {
                self.capability_failures = 0;
                self.generation_failures = 0;
                self.generation_blocked = false;
                self.recovery_probe_failures = 0;
                self.half_open_until = None;
                self.next_recovery_probe_after = None;
                self.retry_after = None;
                self.evidence = Some(evidence);
            }
            ModelUsabilityOutcome::Available => {
                self.capability_failures = 0;
                if self.generation_failures == 0 && !self.generation_blocked {
                    self.recovery_probe_failures = 0;
                    if self.retry_after.is_none_or(|after| evidence.observed_at >= after) {
                        self.retry_after = None;
                    }
                    self.next_recovery_probe_after = None;
                    self.evidence = Some(evidence);
                } else if !self.generation_blocked {
                    let now = evidence.observed_at;
                    let needs_recovery = self.generation_failures >= 2
                        || self.evidence.as_ref().is_none_or(|prior| !prior.is_fresh_at(now));
                    let window_closed = self.half_open_until.is_none_or(|until| now >= until);
                    if needs_recovery && window_closed
                        && self.retry_after.is_none_or(|after| now >= after)
                        && self.next_recovery_probe_after.is_none_or(|after| now >= after) {
                        // A fresh read-only observation AFTER cooldown may
                        // admit one finite recovery window. Five minutes lets
                        // the ordinary 180-second request finish; no heartbeat
                        // or metadata poll extends this window afterwards.
                        let mut probe = evidence;
                        let until = probe.valid_until.min(now + chrono::Duration::minutes(5));
                        probe.valid_until = until;
                        self.recovery_probe_failures = 0;
                        self.half_open_until = Some(until);
                        self.next_recovery_probe_after = Some(until + chrono::Duration::seconds(RECOVERY_PROBE_BASE_SECS));
                        self.evidence = Some(probe);
                    }
                }
            }
            ModelUsabilityOutcome::BindingRejected => {
                self.generation_blocked = true;
                self.generation_failures = self.generation_failures.saturating_add(1);
                self.recovery_probe_failures = 0;
                self.half_open_until = None;
                self.next_recovery_probe_after = None;
                self.retry_after = Some(evidence.observed_at + chrono::Duration::seconds(RECOVERY_PROBE_BASE_SECS));
                self.evidence = None;
            }
            ModelUsabilityOutcome::Unavailable => {
                if !generation && self.is_recovery_probe_due_at(evidence.observed_at) {
                    self.capability_failures = self.capability_failures.saturating_add(1);
                    self.advance_recovery_probe_backoff(evidence.observed_at);
                    self.half_open_until = None;
                    self.evidence = None;
                } else {
                    let already_withdrawn = self.evidence.is_none()
                        && self.half_open_until.is_none_or(|until| evidence.observed_at >= until);
                    let existing_due = self.next_recovery_probe_after.max(self.retry_after);
                    let failures = if generation { &mut self.generation_failures }
                        else { &mut self.capability_failures };
                    *failures = failures.saturating_add(1);
                    let withdraw = *failures >= 2;
                    if generation || withdraw {
                        let base_next = evidence.observed_at + chrono::Duration::seconds(RECOVERY_PROBE_BASE_SECS);
                        let next_at = if already_withdrawn {
                            // A late in-flight generation failure while already
                            // withdrawn must never shorten an established
                            // recovery backoff or reset its backoff step.
                            existing_due.map_or(base_next, |due| due.max(base_next))
                        } else {
                            self.recovery_probe_failures = 0;
                            base_next
                        };
                        self.next_recovery_probe_after = Some(next_at);
                        if withdraw {
                            self.retry_after = Some(next_at);
                        }
                    }
                    if withdraw {
                        self.half_open_until = None;
                        self.evidence = None;
                    }
                }
            }
            ModelUsabilityOutcome::Unknown => {}
        }
        Ok(())
    }

    /// Whether a metadata `Available` observation at `now` would change
    /// nothing here except renewing the evidence window: fresh evidence, no
    /// failure history, block, cooldown or open recovery window.
    pub fn is_settled_available_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.evidence.as_ref().is_some_and(|evidence| evidence.is_fresh_at(now))
            && self.capability_failures == 0
            && self.generation_failures == 0
            && !self.generation_blocked
            && self.half_open_until.is_none_or(|until| now >= until)
            && self.retry_after.is_none_or(|after| now >= after)
    }

    pub fn candidate(
        &self, runtime_id: EntityId, profile_digest: &Digest,
        preference: Option<ComponentPreference>,
    ) -> Option<ComponentCandidate> {
        self.candidate_at(runtime_id, profile_digest, preference, chrono::Utc::now())
    }

    pub fn candidate_at(
        &self, runtime_id: EntityId, profile_digest: &Digest,
        preference: Option<ComponentPreference>, now: chrono::DateTime<chrono::Utc>,
    ) -> Option<ComponentCandidate> {
        let evidence = self.evidence.as_ref()?;
        (self.profile_digest.as_ref() == Some(profile_digest)
            && !self.generation_blocked
            && (self.generation_failures < 2 || self.half_open_until.is_some_and(|until| now < until))
            && self.retry_after.is_none_or(|after| now >= after)
            && evidence.is_fresh_at(now)).then(|| ComponentCandidate {
                runtime_id, profile_digest: profile_digest.clone(), preference,
                usability: Some(evidence.clone()),
            })
    }
}

impl ComponentCandidate {
    pub fn is_usable_at(&self, now: chrono::DateTime<chrono::Utc>) -> bool {
        self.usability.as_ref().is_some_and(|evidence| evidence.is_fresh_at(now))
    }

    /// Re-observing the same usable binding does not revoke an agreed
    /// coordinator merely because a newer successful receipt exists.
    pub fn same_selection_as(&self, previous: &Self) -> bool {
        self.runtime_id == previous.runtime_id && self.profile_digest == previous.profile_digest
            && self.preference == previous.preference
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentPresence {
    pub node_id: EntityId,
    pub identity: Identity,
    pub term: u64,
    pub configuration_revision: u64,
    pub configuration_digest: Digest,
    pub revision: u64,
    pub runtime_id: Option<EntityId>,
    pub candidate: Option<ComponentCandidate>,
    pub committed: Option<ComponentCertificate>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentObservation {
    pub presence: ComponentPresence,
    /// Every authenticated configured member that answered this observation,
    /// including refusals and this node itself. This is the node's direct
    /// neighbourhood, not a claim that it can contact every component member.
    /// An unusable response prevents agreement.
    pub reachable: Vec<EntityId>,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentProposal {
    pub decision_id: EntityId,
    pub branch_id: EntityId,
    pub coordinator: EntityId,
    pub observations: Vec<ComponentObservation>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentAcknowledgement {
    pub node_id: EntityId,
    pub decision_id: EntityId,
    pub proposal_digest: Digest,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentCertificate {
    pub proposal: Box<ComponentProposal>,
    pub acknowledgements: Vec<ComponentAcknowledgement>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct ComponentState {
    revision: u64,
    pending: Option<ComponentAcknowledgement>,
    committed: Option<ComponentCertificate>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CandidateObservation {
    runtime_id: EntityId,
    candidate: Option<ComponentCandidate>,
    observed_at: chrono::DateTime<chrono::Utc>,
}

fn state(conn: &Connection) -> Result<ComponentState> {
    let raw: Option<String> = conn
        .query_row("SELECT v FROM meta WHERE k='component_state'", [], |row| {
            row.get(0)
        })
        .optional()?;
    Ok(raw
        .map(|raw| serde_json::from_str(&raw))
        .transpose()?
        .unwrap_or_default())
}

impl ComponentProposal {
    pub fn members(&self) -> Vec<EntityId> {
        self.observations
            .iter()
            .map(|o| o.presence.node_id)
            .collect()
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            (2..=256).contains(&self.observations.len()),
            "component requires 2..=256 members"
        );
        let members = self.members();
        ensure!(
            members.windows(2).all(|pair| pair[0] < pair[1]),
            "component members must be unique and sorted"
        );
        let first = &self.observations[0].presence;
        for observation in &self.observations {
            let presence = &observation.presence;
            ensure!(
                observation.complete
                    && observation
                        .reachable
                        .windows(2)
                        .all(|pair| pair[0] < pair[1])
                    && observation
                        .reachable
                        .binary_search(&presence.node_id)
                        .is_ok()
                    && observation
                        .reachable
                        .iter()
                        .all(|member| members.binary_search(member).is_ok()),
                "component view is incomplete, unordered or omits an observed member"
            );
            ensure!(
                presence.identity.agent_id == first.identity.agent_id
                    && presence.identity.origin_proof == first.identity.origin_proof
                    && presence.configuration_revision == first.configuration_revision
                    && presence.configuration_digest == first.configuration_digest,
                "component participants differ in subject or committed configuration"
            );
            // Historical certificates are not recursively carried into every
            // next proposal, which would otherwise grow the wire without bound.
            ensure!(
                presence.committed.is_none(),
                "proposal observations must omit historical certificates"
            );
            ensure!(
                presence
                    .candidate
                    .as_ref()
                    .is_none_or(|candidate| { presence.runtime_id == Some(candidate.runtime_id) }),
                "component candidate is not bound to its observed runtime"
            );
        }
        // Each endpoint retains its own complete neighbourhood. No observer
        // may erase an inconvenient neighbour to make a smaller certificate,
        // and one-way contact does not establish a reciprocal component.
        for observation in &self.observations {
            for peer in &self.observations {
                if observation
                    .reachable
                    .binary_search(&peer.presence.node_id)
                    .is_ok()
                {
                    ensure!(
                        peer.reachable
                            .binary_search(&observation.presence.node_id)
                            .is_ok(),
                        "component observations disagree about a reciprocal route"
                    );
                }
            }
        }
        let selected = self
            .observations
            .iter()
            .filter_map(|observation| {
                observation.presence.candidate.as_ref().map(|candidate| {
                    (
                        candidate.preference.as_ref().map(|p| p.rank),
                        observation.presence.node_id,
                    )
                })
            })
            .max_by(|(a_rank, a_id), (b_rank, b_id)| {
                a_rank.cmp(b_rank).then_with(|| b_id.cmp(a_id))
            })
            .context("component has no resident candidate")?
            .1;
        ensure!(
            self.coordinator == selected,
            "component coordinator differs from the agreed preference and stable tie break"
        );
        let coordinator = self
            .observations
            .iter()
            .find(|observation| observation.presence.node_id == self.coordinator)
            .context("component coordinator has no observation")?;
        ensure!(
            coordinator.reachable == members,
            "preferred component coordinator cannot directly confirm every member"
        );
        ensure!(
            self.branch_id
                == EntityId::derived(
                    "availability-component-branch-v1",
                    self.decision_id.to_string().as_bytes()
                ),
            "component branch must identify this exact decision"
        );
        Ok(())
    }
}

impl ComponentCertificate {
    pub fn validate(&self) -> Result<()> {
        self.proposal.validate()?;
        let digest = digest(&self.proposal)?;
        let members = self.proposal.members();
        ensure!(
            self.acknowledgements.len() == members.len(),
            "component certificate requires every member acknowledgement"
        );
        for (observation, acknowledgement) in self
            .proposal
            .observations
            .iter()
            .zip(&self.acknowledgements)
        {
            ensure!(
                acknowledgement.node_id == observation.presence.node_id
                    && acknowledgement.decision_id == self.proposal.decision_id
                    && acknowledgement.proposal_digest == digest
                    && observation.presence.revision.checked_add(1)
                        == Some(acknowledgement.revision),
                "component acknowledgement does not bind its observed revision and exact proposal"
            );
        }
        Ok(())
    }

    pub fn digest(&self) -> Result<Digest> {
        digest(self)
    }
}

/// How long a resident runtime observation remains current local evidence.
/// Its owner must stop before an unrenewed observation reaches this age.
pub const COMPONENT_PRESENCE_FRESH_SECS: i64 = 30;

/// SQLITE_BUSY/LOCKED after the connection's busy timeout, or an admission
/// wait that expired: another local connection or opener held the Node file.
/// A later attempt can succeed; this is not a refused or superseded
/// observation and not invalid durable data.
pub fn node_contention(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<crate::NodeBusy>() || matches!(
        cause.downcast_ref::<rusqlite::Error>(),
        Some(rusqlite::Error::SqliteFailure(failure, _))
            if matches!(failure.code, rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked)
    ))
}

/// 给停止运行留出十秒。首次登记和每次成功续期都从写入的观测时刻起算。
pub const COMPONENT_RENEWAL_WINDOW: Duration =
    Duration::from_secs(COMPONENT_PRESENCE_FRESH_SECS as u64 - 10);

fn renewal_wait(deadline: Instant) -> Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    available(!left.is_zero(), "runtime observation renewal deadline elapsed")?;
    Ok(left.min(Duration::from_millis(250)))
}

/// 续期提交的 SQLite busy 预算。Node 是 DELETE 日志模式：读者持有 SHARED 时
/// 提交要等它释放；SQLite 在 busy 等待期间持有 PENDING，阻止新读者进入，所以
/// 等完读者当前那一条有界语句（`held_object_digests` 分段读）就能提交，而不是
/// 在 250ms 后直接报 `database is locked`。预算有上限，且在截止前留出余量，
/// 过期隔离与“不迟到续期”不变。
const RENEWAL_COMMIT_BUSY_CAP: Duration = Duration::from_millis(2000);
const RENEWAL_DEADLINE_MARGIN: Duration = Duration::from_millis(200);

fn renewal_commit_busy_timeout(deadline: Instant) -> Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    available(!left.is_zero(), "runtime observation renewal deadline elapsed")?;
    Ok(left.saturating_sub(RENEWAL_DEADLINE_MARGIN).min(RENEWAL_COMMIT_BUSY_CAP))
}

/// One committed renewal, and whether its transaction saw no other voter.
#[derive(Debug, Clone, Copy)]
pub struct ComponentRenewal {
    pub observed: Instant,
    pub sole_voter: bool,
}

fn sole_voter(conn: &Connection) -> Result<bool> {
    let node = Node::stored_node_id(conn)?;
    Ok(Node::committed_config(conn)?.is_some_and(|config|
        config.voters().into_iter().map(Some).eq([node])))
}

fn write_observation(
    tx: &rusqlite::Transaction<'_>,
    runtime_id: EntityId,
    candidate: Option<ComponentCandidate>,
) -> Result<Instant> {
    ensure!(candidate.as_ref().is_none_or(|c| c.runtime_id == runtime_id),
        "candidate differs from its resident runtime");
    let observed = Instant::now();
    set(tx, "component_candidate", &CandidateObservation {
        runtime_id, candidate, observed_at: chrono::Utc::now(),
    })?;
    Ok(observed)
}

impl Node {
    pub fn advertise_component_candidate(&mut self, candidate: ComponentCandidate) -> Result<()> {
        self.advertise_component_runtime(candidate.runtime_id, Some(candidate)).map(|_| ())
    }

    pub fn advertise_component_runtime(
        &mut self,
        runtime_id: EntityId,
        candidate: Option<ComponentCandidate>,
    ) -> Result<Instant> {
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        let observed = write_observation(&tx, runtime_id, candidate)?;
        tx.commit()?;
        Ok(observed)
    }

    /// Whether the committed configuration names only this node. Then no other
    /// node can select a successor when the observation expires, so its owner
    /// may renew late.
    pub fn is_sole_voter(&self) -> Result<bool> {
        sole_voter(&self.conn)
    }

    /// The same question on a connection of its own, for an owner whose own
    /// connection is still inside a late renewal. It needs no installation
    /// permit, so contention over the permit cannot hide a changed membership.
    pub fn sole_voter_check(&self) -> Result<impl Fn() -> Result<bool> + Clone + Send + 'static> {
        let path = std::path::PathBuf::from(self.conn.path().context("the Node database has no file")?);
        Ok(move || {
            let conn = Connection::open_with_flags(&path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
            conn.busy_timeout(Duration::from_millis(250))?;
            sole_voter(&conn)
        })
    }

    /// 复用登记连接，每次仍须重新取得安装许可并在写事务内核实所有者。
    /// 由宿主提供同步计时器，Node 无需依赖 Store。
    pub fn refresh_component_runtime<P>(
        &mut self,
        runtime_id: EntityId,
        candidate: Option<ComponentCandidate>,
        deadline: Instant,
        phase: impl Fn(&'static str) -> P,
    ) -> Result<ComponentRenewal> {
        let wait_until = (Instant::now() + renewal_wait(deadline)?).min(deadline);
        let permit = {
            let _phase = phase("node.renew.permit");
            match &self.installation {
                Some(domain) => Some(domain.try_acquire_until(wait_until)?
                    .ok_or(crate::NodeBusy("node installation permit is busy"))?),
                None => None,
            }
        };
        let result: Result<ComponentRenewal> = (|| {
            let tx = {
                let _phase = phase("node.renew.begin");
                self.conn.busy_timeout(renewal_wait(deadline)?)?;
                crate::installation::begin_write_under(&mut self.conn, permit)
                    .context("begin runtime observation renewal")?
            };
            let _transaction = phase("node.renew.transaction");
            let original: Option<CandidateObservation> = meta(&tx, "component_candidate")?
                .map(|raw| serde_json::from_str(&raw))
                .transpose()?;
            let original = original.filter(|old| old.runtime_id == runtime_id)
                .ok_or_else(|| ComponentUnavailable("runtime observation was superseded".into()))?;
            let sole_voter = sole_voter(&tx)?;
            let age = chrono::Utc::now().signed_duration_since(original.observed_at);
            available(age.to_std().is_ok_and(|age| age < COMPONENT_RENEWAL_WINDOW) || sole_voter,
                "runtime observation renewal window elapsed")?;
            renewal_wait(deadline)?;
            let observed = write_observation(&tx, runtime_id, candidate)?;
            // DELETE 日志模式下读者也可能阻塞提交，不能沿用 BEGIN 前的预算。
            let _commit = phase("node.renew.commit");
            tx.busy_timeout(renewal_commit_busy_timeout(deadline)?)?;
            tx.commit().context("commit runtime observation renewal")?;
            renewal_wait(deadline)?;
            Ok(ComponentRenewal { observed, sole_voter })
        })();
        let restored = self.conn.busy_timeout(crate::NODE_BUSY_TIMEOUT);
        let renewal = result?;
        restored?;
        Ok(renewal)
    }

    /// Expiry is only local candidate evidence. It is NOT an authority lease
    /// and never certifies that an older process or external effect stopped.
    pub fn component_presence(&self) -> Result<ComponentPresence> {
        let tx = self.conn.unchecked_transaction()?;
        let snapshot = Self::authority_snapshot_conn(&tx)?;
        let configuration = snapshot
            .configuration
            .context("component requires committed membership")?;
        let candidate: Option<CandidateObservation> = meta(&tx, "component_candidate")?
            .map(|raw| serde_json::from_str(&raw))
            .transpose()?;
        let candidate = candidate.filter(|candidate| {
            let age = chrono::Utc::now()
                .signed_duration_since(candidate.observed_at)
                .num_seconds();
            (0..=COMPONENT_PRESENCE_FRESH_SECS).contains(&age)
        });
        let presence = ComponentPresence {
            node_id: snapshot.node_id,
            identity: snapshot.identity,
            term: snapshot.term,
            configuration_revision: configuration.revision,
            configuration_digest: configuration.digest,
            revision: snapshot.component_revision,
            runtime_id: candidate.as_ref().map(|observation| observation.runtime_id),
            candidate: candidate.and_then(|observation| observation.candidate)
                .filter(|candidate| candidate.is_usable_at(chrono::Utc::now())),
            committed: snapshot.component,
        };
        tx.commit()?;
        Ok(presence)
    }

    pub(crate) fn component_state_conn(
        conn: &Connection,
    ) -> Result<(u64, Option<ComponentCertificate>)> {
        let state = state(conn)?;
        let node_id = Self::stored_node_id(conn)?;
        let identity = Self::stored_identity(conn)?;
        let term = election::state_number(conn, "term")?;
        let configuration = Self::committed_config(conn)?;
        let fence = Self::fencing_token_conn(conn)?;
        if let Some(certificate) = &state.committed {
            certificate.validate()?;
        }
        let committed = state.committed.filter(|certificate| {
            let Some(observation) = certificate
                .proposal
                .observations
                .iter()
                .find(|o| Some(o.presence.node_id) == node_id)
            else {
                return false;
            };
            term == observation.presence.term
                && identity.as_ref().is_some_and(|identity| {
                    identity.agent_id == observation.presence.identity.agent_id
                        && identity.origin_proof == observation.presence.identity.origin_proof
                        && (identity.branch_id == observation.presence.identity.branch_id
                            || (Some(certificate.proposal.coordinator) == node_id
                                && identity.branch_id == certificate.proposal.branch_id))
                })
                && configuration.as_ref().is_some_and(|config| {
                    config.revision == observation.presence.configuration_revision
                        && config.digest == observation.presence.configuration_digest
                })
                && fence.is_none()
                && certificate.acknowledgements.iter().any(|ack| {
                    Some(ack.node_id) == node_id
                        && ack.revision == state.revision
                        && state.pending.as_ref() == Some(ack)
                })
        });
        Ok((state.revision, committed))
    }

    /// Called only after the production adapter has freshly probed this
    /// member's authenticated routes; supplied view contents cannot replace
    /// that independently observed member set.
    pub fn prepare_component(
        &mut self,
        proposal: &ComponentProposal,
        observed: &ComponentObservation,
    ) -> Result<ComponentAcknowledgement> {
        proposal.validate()?;
        available(proposal.observations.iter().find(|observation|
            observation.presence.node_id == proposal.coordinator)
            .and_then(|observation| observation.presence.candidate.as_ref())
            .is_some_and(|candidate| candidate.is_usable_at(chrono::Utc::now())),
            "component coordinator has no fresh model usability evidence")?;
        let proposal_digest = digest(proposal)?;
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        let mut state = state(&tx)?;
        let snapshot = Self::authority_snapshot_conn(&tx)?;
        let own = proposal
            .observations
            .iter()
            .find(|o| o.presence.node_id == snapshot.node_id)
            .context("local member omitted from component proposal")?;
        let mut observed = observed.clone();
        observed.presence.committed = None;
        if let Some(acknowledgement) = &state.pending
            && acknowledgement.decision_id == proposal.decision_id
            && acknowledgement.proposal_digest == proposal_digest
        {
            available(
                state.revision == acknowledgement.revision,
                "component retry was superseded",
            )?;
            return Ok(acknowledgement.clone());
        }
        available(
            &observed == own
                && state.revision == own.presence.revision
                && snapshot.term == own.presence.term
                && snapshot.identity == own.presence.identity
                && snapshot.fence.is_none()
                && snapshot.configuration.as_ref().is_some_and(|config| {
                    config.revision == own.presence.configuration_revision
                        && config.digest == own.presence.configuration_digest
                }),
            "component observation changed before acknowledgement",
        )?;
        let configured = snapshot
            .configuration
            .as_ref()
            .context("missing configuration")?
            .voters();
        ensure!(
            proposal
                .members()
                .iter()
                .all(|member| configured.contains(member)),
            "component contains an unconfigured voter"
        );
        available(
            !snapshot
                .configuration
                .as_ref()
                .context("missing configuration")?
                .has_quorum(&proposal.members().into_iter().collect::<BTreeSet<_>>()),
            "a reachable global quorum must use global control election",
        )?;
        state.revision = state
            .revision
            .checked_add(1)
            .context("component revision exhausted")?;
        let acknowledgement = ComponentAcknowledgement {
            node_id: snapshot.node_id,
            decision_id: proposal.decision_id,
            proposal_digest,
            revision: state.revision,
        };
        state.pending = Some(acknowledgement.clone());
        state.committed = None;
        // Existing command history retains superseded acknowledgements. Its
        // current projection is separate and cannot be restored by old replay.
        let command_id = EntityId::derived(
            "component-ack-v1",
            format!("{}:{}", proposal.decision_id, snapshot.node_id).as_bytes(),
        );
        let result = text(&serde_json::json!({
            "proposal": proposal,
            "acknowledgement": &acknowledgement,
        }))?;
        let old: Option<(String, String)> = tx
            .query_row(
                "SELECT seal,result FROM commands WHERE id=?1",
                [command_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        ensure!(
            old.is_none(),
            "superseded component acknowledgement cannot be renewed"
        );
        tx.execute(
            "INSERT INTO commands VALUES(?1,?2,?3)",
            params![
                command_id.to_string(),
                acknowledgement.proposal_digest.0,
                result
            ],
        )?;
        set(&tx, "component_state", &state)?;
        tx.commit()?;
        Ok(acknowledgement)
    }

    pub fn commit_component(
        &mut self,
        certificate: &ComponentCertificate,
    ) -> Result<ComponentCertificate> {
        certificate.validate()?;
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        let mut state = state(&tx)?;
        let snapshot = Self::authority_snapshot_conn(&tx)?;
        let acknowledgement = certificate
            .acknowledgements
            .iter()
            .find(|ack| ack.node_id == snapshot.node_id)
            .context("local member omitted from component certificate")?;
        let observation = certificate
            .proposal
            .observations
            .iter()
            .find(|o| o.presence.node_id == snapshot.node_id)
            .context("local observation missing")?;
        available(
            state.pending.as_ref() == Some(acknowledgement)
                && state.revision == acknowledgement.revision
                && snapshot.term == observation.presence.term
                && snapshot.identity.agent_id == observation.presence.identity.agent_id
                && snapshot.identity.origin_proof == observation.presence.identity.origin_proof
                && (snapshot.identity.branch_id == observation.presence.identity.branch_id
                    || (certificate.proposal.coordinator == snapshot.node_id
                        && snapshot.identity.branch_id == certificate.proposal.branch_id))
                && snapshot.fence.is_none()
                && snapshot.configuration.as_ref().is_some_and(|config| {
                    config.revision == observation.presence.configuration_revision
                        && config.digest == observation.presence.configuration_digest
                }),
            "component acknowledgement was superseded or global authority changed",
        )?;
        let command_id = EntityId::derived(
            "component-commit-v1",
            format!("{}:{}", certificate.proposal.decision_id, snapshot.node_id).as_bytes(),
        );
        let certificate_digest = certificate.digest()?;
        let certificate_bytes = text(certificate)?;
        let old: Option<(String, String)> = tx
            .query_row(
                "SELECT seal,result FROM commands WHERE id=?1",
                [command_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if let Some((seal, result)) = old {
            ensure!(
                seal == certificate_digest.0 && result == certificate_bytes,
                "component decision conflicts with its retained original certificate"
            );
        } else {
            tx.execute(
                "INSERT INTO commands VALUES(?1,?2,?3)",
                params![
                    command_id.to_string(),
                    certificate_digest.0,
                    certificate_bytes
                ],
            )?;
        }
        state.committed = Some(certificate.clone());
        set(&tx, "component_state", &state)?;
        tx.commit()?;
        Ok(certificate.clone())
    }

    /// A coordinator with a blocked original transition must negotiate a new
    /// branch instead of silently changing the branch named by its certificate.
    /// Retiring only this exact local promise makes later confirmation fail;
    /// original physical effects and all agreement evidence remain retained.
    pub fn relinquish_component_if_current(
        &mut self,
        certificate: &ComponentCertificate,
        reason: &str,
    ) -> Result<()> {
        ensure!(
            !reason.trim().is_empty(),
            "component retirement needs a reason"
        );
        let tx = crate::installation::begin_write(&mut self.conn, self.installation.as_ref())?;
        let snapshot = Self::authority_snapshot_conn(&tx)?;
        available(
            snapshot.component.as_ref() == Some(certificate)
                && certificate.proposal.coordinator == snapshot.node_id,
            "component changed before coordinator retirement",
        )?;
        let mut state = state(&tx)?;
        state.revision = state
            .revision
            .checked_add(1)
            .context("component revision exhausted")?;
        state.pending = None;
        state.committed = None;
        let fact = serde_json::json!({
            "kind": "component.retired",
            "node_id": snapshot.node_id,
            "revision": state.revision,
            "certificate": certificate,
            "reason": reason,
        });
        let command_id = EntityId::derived(
            "component-retirement-v1",
            format!("{}:{}", certificate.proposal.decision_id, snapshot.node_id).as_bytes(),
        );
        tx.execute(
            "INSERT INTO commands VALUES(?1,?2,?3)",
            params![command_id.to_string(), digest(&fact)?.0, text(&fact)?],
        )?;
        set(&tx, "component_state", &state)?;
        tx.commit()?;
        Ok(())
    }
}
