//! Quota admission for one runnable request. It decides *when* the
//! already-registered next step may spend quota, separately from whether a
//! backend has compute capacity: a capacity block is returned as its own
//! outcome and never recorded as a quota state.
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use shenko_types::commit::CommitRef;
use shenko_types::ids::EntityId;
use std::collections::{BTreeMap, HashMap};

use crate::forecast::{AttemptBilling, LocalAttempt};
use crate::model::Range;
use crate::policy::{BackendState, Choice, ModelProfile, PolicyDecision, QuotaPolicy, WindowCost, WindowRef};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AdmissionState {
    /// Allowed in principle; needs a current decision before admission.
    Eligible,
    /// Deliberately paced by policy. No compute permit is held and the
    /// provider is not claimed to be exhausted.
    QuotaPolicyWait,
    /// The provider reports the limit reached.
    ProviderExhausted,
    /// Needed quota is unobserved and policy blocks on unknown.
    ObservationBlocked,
    Admitted,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaAdmission {
    pub admission_id: EntityId,
    pub request_id: EntityId,
    pub decision_id: EntityId,
    pub profile_id: Option<String>,
    /// The output limit covered by the original admission's prices.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<std::num::NonZeroU32>,
    pub state: AdmissionState,
    pub next_eligible_at: Option<DateTime<Utc>>,
    /// Actual admission time; waiting records have no admitted time.
    pub admitted_at: Option<DateTime<Utc>>,
    /// Windows whose periodic pacing was advanced by this admission.
    pub paced_windows: Vec<WindowPace>,
    pub reason: String,
    /// Original admitted estimate; outstanding reservations are tracked separately.
    pub estimated_cost: Vec<WindowCost>,
    pub record_revision: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum AdmissionOutcome {
    Quota(QuotaAdmission),
    /// The same stable admission is already recorded; do not dispatch again.
    Existing { admission: QuotaAdmission },
    /// No configured backend can run: report capacity-blocked, not a quota
    /// wait and not "still thinking".
    CapacityBlocked { reason: String },
    /// Backend availability has not been observed.
    CapacityUnknown { reason: String },
    /// An inconsistent or malformed decision is not an admission.
    Invalid { reason: String },
}

/// A stable request and its still-outstanding per-window reservation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Reservation {
    pub admission: QuotaAdmission,
    pub outstanding: Vec<WindowCost>,
    pub dispatch: Option<DispatchEvidence>,
    pub attempts: Vec<BoundAttempt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BoundAttempt {
    pub window: WindowRef,
    pub ledger_commit: CommitRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowPace {
    pub window: WindowRef,
    /// None means the previously established interval exceeds clock range.
    pub not_before: Option<DateTime<Utc>>,
}

/// Single-writer spacing and reservation state. The owner must persist it
/// before dispatch and supply complete committed attempts when forecasting.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Pacer {
    reservations: BTreeMap<EntityId, Reservation>,
}

impl<'de> Deserialize<'de> for Pacer {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Stored {
            reservations: BTreeMap<EntityId, Reservation>,
        }
        let stored = Stored::deserialize(deserializer)?;
        let pacer = Self { reservations: stored.reservations };
        if !valid_pacer(&pacer) { return Err(serde::de::Error::custom("inconsistent pacer state")); }
        Ok(pacer)
    }
}

impl Pacer {
    /// The durable reservation bound to a stable request id, if any.
    pub fn reservation(&self, request_id: &EntityId) -> Option<&Reservation> {
        self.reservations.get(request_id)
    }

    /// Every outstanding reservation, oldest-request ordering by id.
    pub fn reservations(&self) -> impl Iterator<Item = &Reservation> {
        self.reservations.values()
    }
}

fn profile<'a>(policy: &'a QuotaPolicy, id: &str) -> Option<&'a ModelProfile> {
    policy.profiles.iter().find(|p| p.profile_id == id)
}

fn unavailable(availability: &HashMap<String, BackendState>, profile_id: &str) -> Option<AdmissionOutcome> {
    match availability.get(profile_id).copied().unwrap_or(BackendState::Unknown) {
        BackendState::Available => None,
        BackendState::Unavailable => Some(AdmissionOutcome::CapacityBlocked { reason: "selected backend is unavailable".into() }),
        BackendState::Unknown => Some(AdmissionOutcome::CapacityUnknown { reason: "selected backend availability is unknown".into() }),
    }
}

fn record_admission(pacer: &mut Pacer, admission: QuotaAdmission, outstanding: Vec<WindowCost>) -> AdmissionOutcome {
    if let Some(previous) = pacer.reservations.get(&admission.request_id) {
        let prior = &previous.admission;
        if prior.decision_id == admission.decision_id && prior.profile_id == admission.profile_id
            && prior.max_output_tokens == admission.max_output_tokens
            && prior.state == admission.state && prior.next_eligible_at == admission.next_eligible_at
            && prior.reason == admission.reason && prior.estimated_cost == admission.estimated_cost
            && prior.paced_windows == admission.paced_windows
        {
            return AdmissionOutcome::Existing { admission: prior.clone() };
        }
    }
    pacer.reservations.insert(admission.request_id, Reservation { admission: admission.clone(), outstanding,
        dispatch: None, attempts: Vec::new() });
    AdmissionOutcome::Quota(admission)
}

/// Re-evaluate an already-admitted immutable request under a newer decision.
/// The charge history, bound attempt rows and dispatch evidence are
/// preserved verbatim while the admission record is refreshed; the request
/// is never granted a second budget. Callers must pass the preserved
/// admission time and pacing obligations.
fn reconcile_admission(
    pacer: &mut Pacer,
    admission: QuotaAdmission,
    admitted_at: Option<DateTime<Utc>>,
    paced_windows: Vec<WindowPace>,
) -> AdmissionOutcome {
    let Some(reservation) = pacer.reservations.get_mut(&admission.request_id) else {
        return AdmissionOutcome::Invalid { reason: "reconciled request has no reservation".into() };
    };
    let mut refreshed = admission;
    // The known charge is the preserved outstanding reservation, never a
    // second estimate: this admission must not double-charge the request.
    refreshed.estimated_cost = reservation.outstanding.clone();
    // Bound profile, admission time and pacing obligations are preserved
    // history, not current eligibility: a request parked in a waiting
    // state still owes and still paces exactly what its original dispatch
    // armed, and a later positive decision must find the same profile.
    refreshed.profile_id = reservation.admission.profile_id.clone();
    refreshed.max_output_tokens = reservation.admission.max_output_tokens;
    refreshed.admitted_at = admitted_at;
    refreshed.paced_windows = paced_windows;
    reservation.admission = refreshed;
    AdmissionOutcome::Existing { admission: reservation.admission.clone() }
}

fn valid_pacer(pacer: &Pacer) -> bool {
    let mut original = std::collections::HashSet::new();
    let mut paced = std::collections::HashSet::new();
    let mut outstanding = std::collections::HashSet::new();
    let mut bound = std::collections::HashSet::new();
    for (request_id, reservation) in &pacer.reservations {
        let admission = &reservation.admission;
        if *request_id != admission.request_id { return false; }
        let admitted = admission.state == AdmissionState::Admitted;
        let cancelled = admission.state == AdmissionState::Cancelled;
        if admitted && admission.admitted_at.is_none() { return false; }
        if cancelled && reservation.dispatch.is_none() { return false; }
        if admitted && reservation.dispatch == Some(DispatchEvidence::NeverDispatched) { return false; }
        // Armed dispatch evidence, bound attempt rows and the retained
        // outstanding charge are HISTORY: they survive any later admission
        // state. NeverDispatched remains evidence that nothing was sent and
        // is therefore only legal on a cancelled record.
        if !cancelled && reservation.dispatch == Some(DispatchEvidence::NeverDispatched) { return false; }
        if reservation.dispatch == Some(DispatchEvidence::NeverDispatched) && !reservation.outstanding.is_empty() { return false; }
        original.clear();
        for cost in &admission.estimated_cost {
            if cost.unit.is_empty() || Range::new(cost.amount.lower, cost.amount.upper).is_none()
                || !original.insert(&cost.window) { return false; }
        }
        bound.clear();
        for attempt in &reservation.attempts {
            if !bound.insert(&attempt.window) || !original.contains(&attempt.window)
                || attempt.ledger_commit.ledger_id == EntityId::nil() || attempt.ledger_commit.seq.0 == 0
            {
                return false;
            }
        }
        if reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown) {
            if reservation.outstanding.iter().any(|cost| !bound.contains(&cost.window)) { return false; }
        } else if !reservation.attempts.is_empty() {
            return false;
        }
        paced.clear();
        for pace in &admission.paced_windows {
            if !paced.insert(&pace.window) || !original.contains(&pace.window) { return false; }
            let Some(at) = admission.admitted_at else { return false };
            if pace.not_before.is_some_and(|until| until <= at) { return false; }
        }
        outstanding.clear();
        for cost in &reservation.outstanding {
            if cost.unit.is_empty() || Range::new(cost.amount.lower, cost.amount.upper).is_none()
                || !outstanding.insert(&cost.window)
                || !admission.estimated_cost.iter().any(|original| original.window == cost.window
                    && original.unit == cost.unit && original.amount.upper >= cost.amount.upper)
            {
                return false;
            }
        }
    }
    true
}

/// Outstanding reservations a window's `available` does not already count.
///
/// Per reservation: an attempt the constraint lists keeps the listed rule
/// (covered adds nothing, otherwise its listed charge is subtracted). An
/// armed attempt of the constraint's local ledger at or before its head was
/// read by the forecast, so `available` already counts it — charged, proven
/// to lie in an earlier period, or covered — and it adds nothing. Every other
/// reservation (armed later, unarmed, or of another ledger and unlisted)
/// adds its full outstanding upper bound.
fn reserved_upper(pacer: &Pacer, constraint: &crate::policy::WindowConstraint) -> Option<f64> {
    let mut total = Range::zero();
    for (request_id, reservation) in &pacer.reservations {
        for cost in &reservation.outstanding {
            if cost.window != constraint.window { continue; }
            if cost.unit != constraint.unit { return None; }
            let amount = Range::new(cost.amount.lower, cost.amount.upper)?;
            let mut accounted = Range::zero();
            let mut covered = false;
            if let Some(bound) = reservation.attempts.iter().find(|bound| bound.window == cost.window) {
                let mut listed = false;
                for attempt in constraint.accounted_attempts.iter().filter(|attempt|
                    attempt.request_id == *request_id && attempt.ledger_commit == bound.ledger_commit) {
                    listed = true;
                    if attempt.covered { covered = true; break; }
                    accounted = accounted.checked_add(Range::point(attempt.cost_upper)?)?;
                }
                if !listed && constraint.local_ledger_commit.is_some_and(|head|
                    head.ledger_id == bound.ledger_commit.ledger_id && bound.ledger_commit.seq <= head.seq)
                {
                    continue;
                }
            }
            if !covered {
                let remainder = Range::point(amount.upper)?.checked_sub(accounted)?;
                total = total.checked_add(remainder)?;
            }
        }
    }
    Some(total.upper)
}

fn pacing_deadline(admitted_at: DateTime<Utc>, rate: f64) -> Option<DateTime<Utc>> {
    let millis = (3_600_000.0 / rate).next_up().ceil();
    if !millis.is_finite() || millis > i64::MAX as f64 { return None; }
    Duration::try_milliseconds(millis as i64).and_then(|interval| admitted_at.checked_add_signed(interval))
}

/// Whether this request may go out inside the policy's short burst allowance
/// for one window. Only the pacing interval is relaxed: the window's held
/// budget still bounds the admission, and unconsumed burst is never carried
/// into another window or another period.
fn burst_allows(policy: &QuotaPolicy, pacer: &Pacer, window: &WindowRef, now: DateTime<Utc>) -> bool {
    let Some(burst) = policy.admission_pacing.burst else { return false };
    let since = now.checked_sub_signed(burst.within);
    let admitted = pacer
        .reservations
        .values()
        .filter(|reservation| reservation.dispatch != Some(DispatchEvidence::NeverDispatched))
        .filter_map(|reservation| reservation.admission.admitted_at.map(|at| (reservation, at)))
        .filter(|(_, at)| *at <= now && since.is_none_or(|since| *at > since))
        .filter(|(reservation, _)| {
            reservation.admission.estimated_cost.iter().any(|cost| &cost.window == window)
        })
        .count();
    admitted < burst.max_requests as usize
}

/// Decide admission of `request_id` under a sealed policy decision. The
/// single-writer pacer must be persisted before any external dispatch.
pub fn admit(
    policy: &QuotaPolicy,
    decision: &PolicyDecision,
    request_id: EntityId,
    pacer: &mut Pacer,
    availability: &HashMap<String, BackendState>,
    now: DateTime<Utc>,
) -> AdmissionOutcome {
    let invalid = |reason: &str| AdmissionOutcome::Invalid { reason: reason.into() };
    let (admission_id, revision) = match pacer.reservations.get(&request_id) {
        Some(previous) if previous.admission.state == AdmissionState::Cancelled => {
            return if previous.admission.decision_id == decision.decision_id {
                AdmissionOutcome::Existing { admission: previous.admission.clone() }
            } else { invalid("request already has a terminal or admitted record") };
        }
        Some(previous) if previous.admission.state == AdmissionState::Admitted
            && previous.admission.decision_id == decision.decision_id =>
        {
            return AdmissionOutcome::Existing { admission: previous.admission.clone() };
        }
        Some(previous) => {
            let Some(revision) = previous.admission.record_revision.checked_add(1) else { return invalid("admission revision exhausted") };
            (previous.admission.admission_id, revision)
        }
        None => (EntityId::new(), 0),
    };
    // A request with durable charge history — admitted, or armed with bound
    // attempt rows — re-evaluated under a DIFFERENT decision (expired and
    // recomputed, or superseded by another worker): reconcile the fresh
    // decision against its preserved history instead of rejecting, so the
    // request can neither deadlock nor silently acquire a second budget,
    // and a waiting state cannot erase the armed evidence it carries.
    let reconcile = pacer
        .reservations
        .get(&request_id)
        .is_some_and(|reservation| {
            reservation.admission.state == AdmissionState::Admitted
                || reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown)
        });
    let reconcile_state = reconcile.then(|| {
        let reservation = pacer
            .reservations
            .get(&request_id)
            .expect("reconcile implies a prior reservation");
        (
            reservation.admission.profile_id.clone(),
            reservation.outstanding.clone(),
            reservation.admission.admitted_at,
            reservation.admission.paced_windows.clone(),
        )
    });
    let record = |state, profile_id: Option<&str>, next: Option<DateTime<Utc>>, reason: &str, cost| {
        QuotaAdmission {
            admission_id,
            request_id,
            decision_id: decision.decision_id,
            profile_id: profile_id.map(str::to_owned),
            max_output_tokens: (state == AdmissionState::Admitted).then(||
                profile_id.and_then(|id| profile(policy, id)).and_then(|profile| profile.max_output_tokens))
                .flatten(),
            state,
            next_eligible_at: next,
            admitted_at: (state == AdmissionState::Admitted).then_some(now),
            paced_windows: Vec::new(),
            reason: reason.into(),
            estimated_cost: cost,
            record_revision: revision,
        }
    };
    // Route every record path through `write`: a reconciled (previously
    // admitted) request keeps its armed attempt rows and charge history,
    // while a fresh or waiting record writes through `record_admission`.
    let write = |pacer: &mut Pacer, admission: QuotaAdmission, outstanding: Vec<WindowCost>| {
        if let Some((_, _, admitted_at, paced)) = &reconcile_state {
            return reconcile_admission(pacer, admission, *admitted_at, paced.clone());
        }
        record_admission(pacer, admission, outstanding)
    };
    if crate::policy::validate(policy, now).is_err() {
        return invalid("policy is invalid or unsupported");
    }
    if crate::policy::policy_digest(policy).ok().as_ref() != Some(&decision.policy_digest) {
        return invalid("policy content differs from the sealed decision");
    }
    if decision.policy_id != policy.policy_id || decision.policy_revision != policy.revision
        || now < decision.decided_at || now >= decision.valid_until
    {
        return write(pacer, record(AdmissionState::Eligible, None, None,
            "decision is stale or from the future; recompute before admitting", vec![]), Vec::new());
    }
    if decision.availability.len() != policy.profiles.len()
        || decision.availability.iter().zip(&policy.profiles).any(|(observed, profile)| observed.profile_id != profile.profile_id)
    {
        return invalid("decision does not bind every backend observation");
    }
    if let Choice::Cloud { profile_id, .. } | Choice::Local { profile_id } = &decision.choice {
        if !decision.availability.iter().any(|item| item.profile_id == *profile_id && item.state == BackendState::Available) {
            return invalid("selected backend was not available in the decision");
        }
    }
    let mut changed = false;
    let mut any_available = false;
    let mut any_unknown = false;
    for observed in &decision.availability {
        let current = availability.get(&observed.profile_id).copied().unwrap_or(BackendState::Unknown);
        changed |= current != observed.state;
        any_available |= current == BackendState::Available;
        any_unknown |= current == BackendState::Unknown;
    }
    if changed {
        if !any_available {
            return if any_unknown { AdmissionOutcome::CapacityUnknown { reason: "backend availability is unknown".into() } }
                else { AdmissionOutcome::CapacityBlocked { reason: "no configured backend can run".into() } };
        }
        return write(pacer, record(AdmissionState::Eligible, None, None,
            "backend availability changed; recompute the decision", vec![]), Vec::new());
    }
    match &decision.choice {
        Choice::Cloud { profile_id, effort, rate_per_hour, unbounded_windows } => {
            let Some(p) = profile(policy, profile_id) else {
                return invalid("decided profile no longer configured");
            };
            if p.local { return invalid("cloud choice refers to a local profile"); }
            if let Some(outcome) = unavailable(availability, profile_id) { return outcome; }
            // The decision names the effort level it selected: the request is
            // priced at exactly that level's costs. An
            // unknown level is not silently charged at the profile's default
            // level, and a pre-effort decision names none.
            let Some(priced) = p.costs_at(effort.as_deref()) else {
                return invalid("decided effort level is not configured on its profile");
            };
            if rate_per_hour.is_some_and(|rate| !rate.is_finite() || rate <= 0.0) {
                return invalid("cloud rate must be finite and positive when present");
            }
            let mut seen = std::collections::HashSet::new();
            let mut attempts = std::collections::HashSet::new();
            let mut period_rate: Option<f64> = None;
            for constraint in &decision.constraints {
                if !seen.insert(&constraint.window) { return invalid("duplicate window constraint"); }
                let Some(cost) = priced.iter().find(|cost| cost.window == constraint.window) else { return invalid("constraint is outside the selected effort level"); };
                attempts.clear();
                if cost.unit != constraint.unit || Range::new(cost.amount.lower, cost.amount.upper).is_none()
                    || cost.amount.upper <= 0.0 || constraint.accounted_attempts.iter().any(|a| !a.cost_upper.is_finite()
                        || a.cost_upper < 0.0 || !attempts.insert((a.request_id, a.ledger_commit)))
                {
                    return invalid("invalid cost, unit, or accounted attempt");
                }
                if constraint.next_change.is_some_and(|at| at <= now) {
                    return write(pacer, record(AdmissionState::Eligible, None, None,
                        "window boundary passed; recompute the decision", vec![]), Vec::new());
                }
                match constraint.available {
                    Some(value) if value.is_finite() && value >= 0.0 && !unbounded_windows.contains(&constraint.window) => {}
                    None if policy.on_unknown == crate::policy::UnknownQuota::Admit && unbounded_windows.contains(&constraint.window) => {}
                    _ => return invalid("invalid or unapproved unknown window budget"),
                }
                if let Some(rate) = constraint.rate_per_hour {
                    if !rate.is_finite() || rate <= 0.0 || constraint.available.is_none() || constraint.next_change.is_none() {
                        return invalid("invalid per-window pacing rate");
                    }
                    period_rate = Some(period_rate.map_or(rate, |prior| prior.min(rate)));
                }
            }
            if seen.len() != priced.len() || unbounded_windows.len() != decision.constraints.iter().filter(|c| c.available.is_none()).count()
                || *rate_per_hour != period_rate
            {
                return invalid("decision does not bind every cost, unknown window, and pacing rate");
            }
            // Reconcile an already-admitted immutable request: its request,
            // bound profile and preserved charge history are kept while the
            // fresh decision re-authorizes the same profile and still covers
            // every outstanding window upper bound. The request is never
            // granted a second budget; a decision that no longer covers the
            // charge parks the reservation in a wait state instead of
            // deadlocking it.
            if let Some((previous_profile, charged, admitted_at, paced)) = &reconcile_state {
                let covered = previous_profile.as_deref() == Some(profile_id.as_str())
                    && charged.iter().all(|cost| {
                        decision.constraints.iter().any(|constraint| {
                            constraint.window == cost.window && constraint.unit == cost.unit
                        })
                    });
                let next = if covered {
                    None
                } else {
                    decision
                        .constraints
                        .iter()
                        .filter_map(|constraint| constraint.next_change)
                        .max()
                };
                let admission = record(
                    if covered { AdmissionState::Admitted } else { AdmissionState::QuotaPolicyWait },
                    previous_profile.as_deref(),
                    next,
                    if covered { "decision reconciled against preserved armed charge" }
                        else { "refreshed decision no longer covers the preserved armed charge" },
                    vec![],
                );
                return reconcile_admission(pacer, admission, *admitted_at, paced.clone());
            }
            let mut eligible_at = None::<DateTime<Utc>>;
            for constraint in &decision.constraints {
                // A short burst allowance lets planned work proceed above the
                // sustainable rate without touching the budget: the window
                // ceiling below still bounds every admission.
                if burst_allows(policy, pacer, &constraint.window, now) { continue; }
                for reservation in pacer.reservations.values().filter(|r| r.dispatch != Some(DispatchEvidence::NeverDispatched)) {
                    let Some(admitted_at) = reservation.admission.admitted_at else { continue };
                    let Some(cost) = reservation.admission.estimated_cost.iter().find(|cost| cost.window == constraint.window) else { continue };
                    if cost.unit != constraint.unit { return invalid("previous admission uses a different window unit"); }
                    for pace in reservation.admission.paced_windows.iter().filter(|pace| pace.window == constraint.window) {
                        let Some(next) = pace.not_before else {
                            return write(pacer, record(AdmissionState::QuotaPolicyWait, Some(profile_id), None,
                                "pacing interval exceeds the representable clock range", vec![]), Vec::new());
                        };
                        if now < next { eligible_at = Some(eligible_at.map_or(next, |prior| prior.max(next))); }
                    }
                    // A newly slower rate also constrains the previous
                    // admission, including a bucket-to-period transition.
                    if let Some(rate) = constraint.rate_per_hour {
                        let Some(next) = pacing_deadline(admitted_at, rate) else {
                            return write(pacer, record(AdmissionState::QuotaPolicyWait, Some(profile_id), None,
                                "pacing interval exceeds the representable clock range", vec![]), Vec::new());
                        };
                        if now < next { eligible_at = Some(eligible_at.map_or(next, |prior| prior.max(next))); }
                    }
                    // A policy may also demand a hard floor between two
                    // admissions that charge the same window.
                    if let Some(interval) = policy.admission_pacing.minimum_interval {
                        if let Some(next) = admitted_at.checked_add_signed(interval) {
                            if now < next { eligible_at = Some(eligible_at.map_or(next, |prior| prior.max(next))); }
                        }
                    }
                }
            }
            if let Some(next) = eligible_at {
                return write(pacer, record(AdmissionState::QuotaPolicyWait, Some(profile_id), Some(next),
                    "paced to each window's sustainable rate", vec![]), Vec::new());
            }
            for constraint in &decision.constraints {
                let Some(limit) = constraint.available else { continue };
                let Some(cost) = priced.iter().find(|cost| cost.window == constraint.window) else { return invalid("constraint is outside the selected effort level") };
                let Some(total) = reserved_upper(pacer, constraint).and_then(Range::point)
                    .and_then(|reserved| reserved.checked_add(Range::point(cost.amount.upper)?)) else {
                    return invalid("reservation arithmetic is invalid or overflowing");
                };
                if total.upper > limit {
                    return write(pacer, record(AdmissionState::QuotaPolicyWait, Some(profile_id),
                        constraint.next_change, "window budget is reserved by outstanding requests", vec![]), Vec::new());
                }
            }
            let costs = priced.to_vec();
            let mut admission = record(AdmissionState::Admitted, Some(profile_id), None, "within quota and pacing bounds", costs.clone());
            for constraint in &decision.constraints {
                let Some(rate) = constraint.rate_per_hour else { continue };
                let not_before = pacing_deadline(now, rate);
                admission.paced_windows.push(WindowPace { window: constraint.window.clone(), not_before });
            }
            write(pacer, admission, costs)
        }
        Choice::Local { profile_id } => {
            let Some(p) = profile(policy, profile_id) else { return invalid("decided profile no longer configured") };
            if !p.local || !decision.constraints.is_empty() { return invalid("local choice has inconsistent constraints"); }
            if let Some(outcome) = unavailable(availability, profile_id) { return outcome; }
            if let Some((previous_profile, charged, admitted_at, paced)) = &reconcile_state {
                let covered = previous_profile.as_deref() == Some(profile_id.as_str())
                    && charged.is_empty();
                let admission = record(
                    if covered { AdmissionState::Admitted } else { AdmissionState::QuotaPolicyWait },
                    previous_profile.as_deref(),
                    None,
                    if covered { "decision reconciled against preserved armed charge" }
                        else { "refreshed decision no longer covers the preserved armed charge" },
                    vec![],
                );
                return reconcile_admission(pacer, admission, *admitted_at, paced.clone());
            }
            let admission = record(AdmissionState::Admitted, Some(profile_id), None, "local profile draws no provider quota", vec![]);
            write(pacer, admission, Vec::new())
        }
        Choice::Wait { until } if until.is_some_and(|at| at <= now) => {
            write(pacer, record(AdmissionState::Eligible, None, None, "window boundary passed; recompute", vec![]), Vec::new())
        }
        Choice::Wait { until } => write(pacer, record(AdmissionState::QuotaPolicyWait, None, *until, "budget returns after reset", vec![]), Vec::new()),
        Choice::ProviderExhausted { until, .. } if until.is_some_and(|at| at <= now) => {
            write(pacer, record(AdmissionState::Eligible, None, None, "window boundary passed; recompute", vec![]), Vec::new())
        }
        Choice::ProviderExhausted { until, .. } => {
            write(pacer, record(AdmissionState::ProviderExhausted, None, *until, "provider reports the limit reached", vec![]), Vec::new())
        }
        Choice::ObservationBlocked { .. } => {
            write(pacer, record(AdmissionState::ObservationBlocked, None, None, "needed quota unobserved; policy blocks", vec![]), Vec::new())
        }
        Choice::CapacityUnknown { profiles } => {
            if profiles.iter().any(|profile| decision.availability.iter().any(|item|
                item.profile_id == *profile && item.state == BackendState::Unknown)) {
                AdmissionOutcome::CapacityUnknown { reason: "a potentially usable backend has unknown availability".into() }
            } else {
                invalid("unknown-capacity decision has no unknown backend")
            }
        }
        Choice::NoBackend => {
            let mut unknown = false;
            for profile in &policy.profiles {
                match availability.get(&profile.profile_id).copied().unwrap_or(BackendState::Unknown) {
                    BackendState::Available => return invalid("backend availability changed; recompute decision"),
                    BackendState::Unknown => unknown = true,
                    BackendState::Unavailable => {}
                }
            }
            if unknown {
                AdmissionOutcome::CapacityUnknown { reason: "backend availability is not fully observed".into() }
            } else {
                AdmissionOutcome::CapacityBlocked { reason: "no configured backend can run".into() }
            }
        }
    }
}

/// Decide admission of `request_id` under a replaceable cadence strategy
///
///
/// The cadence strategy is read *before* the durable transition and may only
/// withhold a fresh admission it would otherwise be granted. The library's
/// own state machine stays authoritative in every other direction:
///
/// * a plan can never grant an admission the durable state refuses, so a
///   deferral can neither fake balance nor bypass pacing;
/// * a request that is already admitted, or armed with bound attempt rows,
///   keeps its preserved charge history and pacing debt — a later cadence
///   opinion cannot downgrade evidence that a wire send may have happened;
/// * a capacity, validity or cancellation outcome is returned verbatim; a
///   cadence cannot turn it into a quota wait;
/// * withholding never writes an outstanding reservation, so no budget is
///   consumed and no armed attempt row is implied.
///
/// A refusal is a typed [`crate::strategy::StrategyError`] and leaves the
/// pacer untouched: the caller decides what it means and never records a
/// fabricated outcome.
pub fn admit_with_cadence(
    policy: &QuotaPolicy,
    decision: &PolicyDecision,
    request_id: EntityId,
    pacer: &mut Pacer,
    availability: &HashMap<String, BackendState>,
    now: DateTime<Utc>,
    cadence: &dyn crate::strategy::QuotaCadence,
) -> Result<AdmissionOutcome, crate::strategy::StrategyError> {
    use crate::strategy::{CadencePlan, CadenceRequest};

    let plan = cadence.plan(CadenceRequest {
        policy,
        decision,
        request_id,
        pacer,
        availability,
        now,
    })?;
    let CadencePlan::Defer { until, reason } = plan else {
        return Ok(admit(policy, decision, request_id, pacer, availability, now));
    };
    // A deadline that is not still ahead means "re-evaluate when new
    // evidence arrives": the gate's bounded wait clock decides then.
    let until = until.filter(|at| *at > now);
    // The durable transition is computed on a scratch copy so a deferral can
    // never leave a reservation, pacing advance or reconciliation behind.
    let mut scratch = pacer.clone();
    let baseline = admit(policy, decision, request_id, &mut scratch, availability, now);
    let granted = match &baseline {
        AdmissionOutcome::Quota(admission) | AdmissionOutcome::Existing { admission } => {
            admission.state == AdmissionState::Admitted
        }
        _ => false,
    };
    // Preserved history outranks a cadence opinion: an admitted request or
    // armed/unknown dispatch evidence is never rewritten by a deferral.
    let fresh = pacer.reservations.get(&request_id).is_none_or(|reservation| {
        reservation.admission.state != AdmissionState::Admitted
            && reservation.dispatch.is_none()
    });
    if !granted || !fresh {
        *pacer = scratch;
        return Ok(baseline);
    }
    let profile_id = match &baseline {
        AdmissionOutcome::Quota(admission) | AdmissionOutcome::Existing { admission } => {
            admission.profile_id.clone()
        }
        _ => None,
    };
    let (admission_id, revision) = match pacer.reservations.get(&request_id) {
        Some(previous) => (
            previous.admission.admission_id,
            match previous.admission.record_revision.checked_add(1) {
                Some(revision) => revision,
                None => {
                    return Ok(AdmissionOutcome::Invalid {
                        reason: "admission revision exhausted".into(),
                    })
                }
            },
        ),
        None => (EntityId::new(), 0),
    };
    let mut held = String::from("cadence deferred: ");
    held.push_str(&crate::strategy::bounded_reason(&reason));
    Ok(record_admission(
        pacer,
        QuotaAdmission {
            admission_id,
            request_id,
            decision_id: decision.decision_id,
            profile_id,
            max_output_tokens: None,
            state: AdmissionState::QuotaPolicyWait,
            next_eligible_at: until,
            admitted_at: None,
            paced_windows: Vec::new(),
            reason: held,
            estimated_cost: Vec::new(),
            record_revision: revision,
        },
        Vec::new(),
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchEvidence {
    NeverDispatched,
    ArmedOrUnknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArmError {
    MissingReservation,
    IdentityMismatch,
    InvalidState,
    AttemptMismatch,
    RevisionOverflow,
}

impl std::fmt::Display for ArmError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "quota arm error: {self:?}")
    }
}

impl std::error::Error for ArmError {}

/// Bind the original durable attempt for each quota window before dispatch.
/// A retry of the same binding is idempotent; a different binding is rejected.
pub fn mark_armed(pacer: &mut Pacer, admission: &QuotaAdmission, attempts: &[LocalAttempt]) -> Result<QuotaAdmission, ArmError> {
    let Some(reservation) = pacer.reservations.get_mut(&admission.request_id) else { return Err(ArmError::MissingReservation) };
    if reservation.admission.admission_id != admission.admission_id
        || reservation.admission.decision_id != admission.decision_id
    {
        return Err(ArmError::IdentityMismatch);
    }
    if reservation.admission.state != AdmissionState::Admitted { return Err(ArmError::InvalidState); }
    if attempts.len() != reservation.admission.estimated_cost.len() { return Err(ArmError::AttemptMismatch); }
    let mut bound = Vec::with_capacity(attempts.len());
    for cost in &reservation.admission.estimated_cost {
        let mut found = attempts.iter().filter(|attempt| attempt.request_id == admission.request_id
            && attempt.provider_id == cost.window.provider_id && attempt.account_scope_ref == cost.window.account_scope_ref
            && attempt.window_key == cost.window.window_key && attempt.unit == cost.unit);
        let Some(attempt) = found.next() else { return Err(ArmError::AttemptMismatch) };
        if found.next().is_some() || attempt.billing != AttemptBilling::Unknown
            || attempt.ledger_commit.ledger_id == EntityId::nil() || attempt.ledger_commit.seq.0 == 0
            || Range::new(attempt.cost.lower, attempt.cost.upper).is_none() || attempt.cost.upper > cost.amount.upper
        {
            return Err(ArmError::AttemptMismatch);
        }
        bound.push(BoundAttempt { window: cost.window.clone(), ledger_commit: attempt.ledger_commit });
    }
    if reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown) {
        return if reservation.attempts == bound { Ok(reservation.admission.clone()) } else { Err(ArmError::AttemptMismatch) };
    }
    if reservation.dispatch.is_some() || reservation.admission != *admission { return Err(ArmError::IdentityMismatch); }
    let revision = admission.record_revision.checked_add(1).ok_or(ArmError::RevisionOverflow)?;
    reservation.attempts = bound;
    reservation.dispatch = Some(DispatchEvidence::ArmedOrUnknown);
    reservation.admission.record_revision = revision;
    Ok(reservation.admission.clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancellationError {
    MissingReservation,
    IdentityMismatch,
    InvalidCost,
    InvalidState,
    MissingAttempt,
    RevisionOverflow,
}

impl std::fmt::Display for CancellationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "quota cancellation error: {self:?}")
    }
}

impl std::error::Error for CancellationError {}

/// A never-dispatched request releases its reservation. An armed or unknown
/// request keeps an uncertain charge until same-ledger coverage is proven.
pub fn cancel(pacer: &mut Pacer, admission: &QuotaAdmission, evidence: DispatchEvidence)
    -> Result<(QuotaAdmission, Vec<WindowCost>), CancellationError>
{
    let (cancelled, retained) = {
        let Some(reservation) = pacer.reservations.get_mut(&admission.request_id) else {
            return Err(CancellationError::MissingReservation);
        };
        if reservation.admission.admission_id != admission.admission_id
            || reservation.admission.decision_id != admission.decision_id
        {
            return Err(CancellationError::IdentityMismatch);
        }
        if reservation.dispatch.is_some_and(|dispatch| dispatch != evidence) {
            return Err(CancellationError::InvalidState);
        }
        if reservation.admission.state == AdmissionState::Cancelled {
            return Ok((reservation.admission.clone(), reservation.outstanding.clone()));
        }
        if reservation.admission != *admission { return Err(CancellationError::IdentityMismatch); }
        if evidence == DispatchEvidence::ArmedOrUnknown && reservation.dispatch != Some(DispatchEvidence::ArmedOrUnknown) {
            return Err(CancellationError::MissingAttempt);
        }
        let revision = admission.record_revision.checked_add(1).ok_or(CancellationError::RevisionOverflow)?;
        let retained = match evidence {
            DispatchEvidence::NeverDispatched => Vec::new(),
            DispatchEvidence::ArmedOrUnknown => reservation.outstanding.iter().map(|cost| {
                let amount = Range::new(0.0, cost.amount.upper).ok_or(CancellationError::InvalidCost)?;
                Ok(WindowCost { window: cost.window.clone(), unit: cost.unit.clone(), amount })
            }).collect::<Result<Vec<_>, CancellationError>>()?,
        };
        let mut cancelled = admission.clone();
        cancelled.state = AdmissionState::Cancelled;
        cancelled.record_revision = revision;
        reservation.admission = cancelled.clone();
        reservation.outstanding = retained.clone();
        reservation.dispatch = Some(evidence);
        if evidence == DispatchEvidence::NeverDispatched { reservation.attempts.clear(); }
        (cancelled, retained)
    };
    Ok((cancelled, retained))
}

/// The caller holds the sealed result of an armed send, and it says that the
/// provider was never reached. The send costs nothing and its reservation
/// ends. Returns false when the send is not armed any more.
pub fn release_unsent(pacer: &mut Pacer, send_id: EntityId) -> Result<bool, CancellationError> {
    let Some(reservation) = pacer.reservations.get_mut(&send_id)
        .filter(|reservation| reservation.dispatch == Some(DispatchEvidence::ArmedOrUnknown))
    else { return Ok(false); };
    let revision = reservation.admission.record_revision.checked_add(1).ok_or(CancellationError::RevisionOverflow)?;
    reservation.admission.state = AdmissionState::Cancelled;
    reservation.admission.record_revision = revision;
    reservation.dispatch = Some(DispatchEvidence::NeverDispatched);
    reservation.outstanding.clear();
    reservation.attempts.clear();
    Ok(true)
}
