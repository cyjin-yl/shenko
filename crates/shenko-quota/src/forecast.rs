//! Rolling planning baseline: per window, the budget that can still
//! be planned before its period ends and the steady rate that spends it.
//! Every quantity stays in its window's unit and account; whatever cannot be
//! determined makes the result unknown instead of a guessed number.
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use shenko_types::commit::CommitRef;
use shenko_types::ids::EntityId;

use crate::model::*;

/// Billing state of one local request attempt, as far as we know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttemptBilling {
    /// Finished with a measured or estimated cost range.
    Settled,
    /// The amount is not measured: the attempt may have cost anything up to
    /// its upper bound, and is never refunded just because we stopped it.
    /// Whether and when the provider finished it is a separate fact
    /// ([`LocalAttempt::ended`]); an unknown amount can still have a known end.
    Unknown,
}

/// Provider-terminal evidence for one attempt: the provider finished it.
///
/// Only a provider-terminal result sets it. A cancel, a disconnect, a
/// caller-side timeout or an unknown outcome is no end: the provider may
/// still bill the attempt later, so it stays open forever.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptEnded {
    /// Local clock reading taken after the terminal result arrived. Every
    /// consumption of the attempt happened at or before this instant, up to
    /// the clock uncertainty its reader records.
    pub by: DateTime<Utc>,
    /// The commit of the transaction that recorded this end on the attempt
    /// rows of the send.
    pub commit: CommitRef,
}

/// One dispatched attempt charged against one provider window of one
/// account, in that window's unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalAttempt {
    pub request_id: EntityId,
    pub provider_id: String,
    pub account_scope_ref: String,
    pub window_key: String,
    pub unit: String,
    /// Where the attempt was committed locally; only comparable with a
    /// coverage proof from the same ledger.
    pub ledger_commit: CommitRef,
    pub cost: Range,
    pub billing: AttemptBilling,
    /// Provider-terminal evidence. Rows recorded before it existed, and
    /// attempts that never reached a provider-terminal result, have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<AttemptEnded>,
}

impl LocalAttempt {
    fn charge(&self) -> Option<Range> {
        let cost = Range::new(self.cost.lower, self.cost.upper)?;
        match self.billing {
            AttemptBilling::Settled => Some(cost),
            AttemptBilling::Unknown => Range::new(0.0, cost.upper),
        }
    }
}

/// Planning inputs per window, in the window's unit.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowAssumptions {
    pub reserve: f64,
    pub margin: f64,
    /// Expected consumption by other clients over the caller's planning
    /// horizon. Needed for any shared window; absent means unknown.
    pub external: Option<Range>,
}

impl Default for WindowAssumptions {
    fn default() -> Self {
        Self { reserve: 0.0, margin: 0.0, external: None }
    }
}

impl WindowAssumptions {
    pub(crate) fn valid(&self) -> bool {
        let amount = |v: f64| v.is_finite() && v >= 0.0;
        amount(self.reserve)
            && amount(self.margin)
            && self.external.is_none_or(|e| Range::new(e.lower, e.upper).is_some())
    }
}

/// How a reading that is no longer fresh may be used. The choice belongs to
/// the caller's policy; the forecast records which one was applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StaleUse {
    /// Stale readings plan nothing.
    Refuse,
    /// Plan from the last known reading, marked as stale.
    LastKnown,
}

/// Legacy forecasts serialized without an options field default to the most
/// conservative pair: zero lifetime and stale readings refused, so an old
/// record can never masquerade as having been made from live evidence.
impl Default for ForecastOptions {
    fn default() -> Self {
        Self { ttl: chrono::Duration::zero(), stale: StaleUse::Refuse, clock_uncertainty: chrono::Duration::zero() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForecastOptions {
    /// How long a reading from this source stays current.
    pub ttl: chrono::Duration,
    pub stale: StaleUse,
    /// The largest assumed offset between the local clock that stamped an
    /// attempt's end and the provider's clock that placed a period boundary.
    /// It widens every period-boundary comparison. Zero (the value every
    /// earlier forecast implicitly assumed) is omitted from the record.
    #[serde(default, skip_serializing_if = "is_zero_duration")]
    pub clock_uncertainty: chrono::Duration,
}

pub(crate) fn is_zero_duration(duration: &chrono::Duration) -> bool {
    duration.is_zero()
}

/// The resolution of a provider-announced period end. The statusline
/// reports `resets_at` in whole epoch seconds, so the true boundary can lie
/// up to one second before the announced instant.
pub const PERIOD_END_RESOLUTION: chrono::Duration = chrono::Duration::seconds(1);

/// The ledger facts one forecast is computed from, read together.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ForecastInputs {
    /// Attempts on the snapshot's account that may still charge its windows.
    /// A reader may leave out attempts it has proven to lie before the
    /// window's period floor; every other attempt at or before
    /// `local_ledger_commit` must be present.
    pub attempts: Vec<LocalAttempt>,
    /// Per window key: the latest provider-announced fixed-period end of
    /// the same provider, account and source contract that had passed (with
    /// the clock uncertainty) when the snapshot was observed.
    pub period_floors: HashMap<String, DateTime<Utc>>,
    /// The local ledger head the attempts were read at. Every attempt of this
    /// ledger at or before it is accounted for by the forecast without being
    /// listed. `None` asserts no head: every charged attempt is listed.
    pub local_ledger_commit: Option<CommitRef>,
}

/// How long the source evidence used for this forecast can be relied on.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum SourceValidity {
    /// Exclusive bound: the source is fresh strictly before this instant.
    FreshUntil { exclusive: DateTime<Utc> },
    /// This forecast was explicitly made from a stale last-known reading.
    LastKnown,
    /// Older or invalid evidence has no usable freshness proof.
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Planning {
    /// A_j and r_j = A_j / T_j for a window with an observed period end.
    Period { available: f64, per_hour: f64, resets_at: DateTime<Utc> },
    /// A token bucket: spend what is there, it refills continuously. No
    /// period formula applies.
    Replenishing { remaining: Range, refill_by: Option<DateTime<Utc>> },
    Unknown { reason: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AccountedAttempt {
    pub request_id: EntityId,
    pub ledger_commit: CommitRef,
    /// Conservative upper bound already considered in this window.
    pub cost_upper: f64,
    /// Only a same-ledger provider coverage proof can set this to true.
    pub covered: bool,
}

/// Evidence about the original observation, not a claim that it is still fresh.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderExhaustionEvidence {
    /// No independently reported empty provider limit is established.
    #[default]
    Unknown,
    /// A provider-origin hard-limit window independently proves zero: either
    /// reported remaining is zero, or reported usage and capacity prove it.
    ReportedEmpty,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowForecast {
    pub window_key: String,
    pub unit: String,
    pub remaining: Option<Range>,
    /// Legacy forecasts have no proof of provider-reported exhaustion.
    #[serde(default)]
    pub provider_exhaustion: ProviderExhaustionEvidence,
    pub unreflected_own_cost: Option<Range>,
    pub external_cost: Option<Range>,
    /// Exact inputs used to produce this window's plan.
    pub assumptions: WindowAssumptions,
    /// Charged attempts that the forecast's `local_ledger_commit` does not
    /// already identify: attempts of other ledgers, or of the local ledger
    /// after its head. A forecast recorded without a head lists every charged
    /// attempt. Always serialized, so recorded decisions keep their bytes.
    pub accounted_attempts: Vec<AccountedAttempt>,
    /// The provider-announced period end this window's own cost was counted
    /// from: an attempt whose provider-terminal end lies before it, with the
    /// clock uncertainty and the boundary resolution, was billed to an
    /// earlier period. Only fixed and calendar periods have one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub period_floor: Option<DateTime<Utc>>,
    /// Freshness of the reading this window was planned from.
    pub basis: Freshness,
    pub planning: Planning,
}

/// How far the produced plan can be trusted (`confidence`).
///
/// It is derived from the recorded reading only — never from the model's own
/// opinion of the numbers, and never promoted by an attempt to spend more.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Confidence {
    /// No plan could be made (no reading, stale refused, unknown window):
    /// nothing is claimed.
    #[default]
    Unknown,
    /// Last-known or shared evidence: usable for planning, but it cannot
    /// establish the current balance.
    Low,
    /// Fresh provider figures with a partly shared or partly estimated
    /// account.
    Medium,
    /// Fresh, provider-reported figures for an exclusively used account.
    High,
}

impl Confidence {
    /// Whether this is the unknown default, which serializes to no key.
    pub fn is_unknown(&self) -> bool {
        matches!(self, Self::Unknown)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuotaForecast {
    pub forecast_id: EntityId,
    pub based_on_snapshot: EntityId,
    pub provider_id: String,
    pub account_scope_ref: String,
    pub computed_at: DateTime<Utc>,
    pub freshness: Freshness,
    /// Legacy forecasts have no source lifetime proof and remain unknown.
    #[serde(default)]
    pub source_validity: SourceValidity,
    /// The exact lifetime/stale-use inputs this forecast was computed under.
    /// Legacy rows without it deserialize to the conservative default.
    #[serde(default)]
    pub options: ForecastOptions,
    /// The forecast strategy that produced these numbers, as `id@version`
    /// (`cost_model_version`). A forecast recorded before the
    /// replaceable-strategy seam keeps it absent: unknown, never guessed as
    /// the built-in baseline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_model_version: Option<String>,
    /// How far ahead this forecast's own evidence reaches: the nearest period
    /// end or bucket refill after `computed_at` (`horizon`).
    /// `None` when no window states a boundary, which is unknown rather than
    /// infinite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizon: Option<chrono::Duration>,
    /// How much the produced plan can be trusted, derived only from the
    /// recorded reading: fresh provider-reported figures for an exclusive
    /// account support more than a last-known or shared one. A legacy
    /// forecast keeps `unknown`.
    #[serde(default, skip_serializing_if = "Confidence::is_unknown")]
    pub confidence: Confidence,
    /// The local ledger head the attempts were read at (`local_ledger_commit`).
    /// Every attempt of that ledger at or before it is accounted for in each
    /// window: charged, proven to lie in an earlier period, or covered.
    /// Legacy forecasts have none and list every charged attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_ledger_commit: Option<CommitRef>,
    pub windows: Vec<WindowForecast>,
    /// Expected windows with no usable reading: unknown, never full or exhausted.
    pub unobserved: Vec<AbsentWindow>,
}

/// The material content of a forecast: what a reader would notice.
///
/// It is the comparison point for merging repeated notifications. A
/// recomputation that produces the same planning view stays quiet; a
/// forecast whose plan moved is a fact the subject may act on.
pub fn forecast_material(forecast: &QuotaForecast) -> String {
    let windows = forecast
        .windows
        .iter()
        .map(|window| {
            format!(
                "{}|{}|{:?}|{:?}|{}|{}",
                window.window_key,
                window.unit,
                window.basis,
                window.planning,
                window.remaining.map(|range| format!("{}..{}", range.lower, range.upper)).unwrap_or_default(),
                window
                    .unreflected_own_cost
                    .map(|range| format!("{}..{}", range.lower, range.upper))
                    .unwrap_or_default(),
            )
        })
        .collect::<Vec<_>>()
        .join(";");
    format!(
 "{:?}|{:?}|{}|{:?}|{:?}|{:?}|{:?}",
        forecast.freshness,
        forecast.source_validity,
        windows,
        forecast.unobserved,
        // How much the plan can be trusted is something the subject notices,
        // so a confidence change is a material change of the same numbers.
        forecast.confidence,
        // So is a plan produced by a different algorithm, or one that now
        // reaches a different horizon: the same numbers from a changed
        // strategy are not the same fact.
        forecast.cost_model_version,
        forecast.horizon,
    )
}

/// Whether a fixed-period reading may count its own cost from a period
/// floor: only a working provider reading of a fixed or calendar period.
/// Rolling windows, token buckets and unknown kinds have no boundary that
/// divides consumption into periods. A boundary the ledger cannot store
/// exactly (outside the nanosecond range) gives no floor: the window keeps
/// every attempt instead of failing the whole reading.
pub fn period_floor_applies(snapshot: &QuotaSnapshot, window: &QuotaWindow) -> bool {
    matches!(window.kind, WindowKind::Fixed | WindowKind::Calendar)
        && window.resets_at.is_none_or(|at| at.timestamp_nanos_opt().is_some())
        && snapshot.observation_status == ObservationStatus::Available
        && matches!(snapshot.source_kind,
            SourceKind::ApiHeaders | SourceKind::AdminApi | SourceKind::CliStatusline | SourceKind::CliUi)
}

/// The fixed-period ends a reading announces: `(window_key, resets_at)` for
/// every window whose boundary can later serve as a period floor. A reader
/// records them when the snapshot is recorded; nothing else qualifies.
pub fn announced_period_ends(snapshot: &QuotaSnapshot) -> Vec<(&str, DateTime<Utc>)> {
    snapshot.windows.iter()
        .filter(|window| period_floor_applies(snapshot, window))
        .filter_map(|window| window.resets_at.map(|at| (window.window_key.as_str(), at)))
        .collect()
}

/// Own usage of this account's window that the snapshot does not reflect.
/// A coverage proof only settles attempts committed in the same ledger;
/// for any other attempt the overlap stays open (from nothing to its upper
/// bound), so neither double counting nor premature settling.
///
/// An attempt whose provider-terminal end lies before the period floor `B`
/// (`ended.by + clock_uncertainty + resolution <= B`) was consumed in an
/// earlier period and does not charge this one. Nothing else leaves: an
/// attempt without terminal evidence, or one that may have run across the
/// boundary, stays charged.
fn unreflected(
    snapshot: &QuotaSnapshot,
    window: &QuotaWindow,
    inputs: &ForecastInputs,
    floor: Option<DateTime<Utc>>,
    clock_uncertainty: chrono::Duration,
) -> Option<(Range, Vec<AccountedAttempt>)> {
    let mut total = Range::zero();
    let mut accounted = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let earlier_period = |attempt: &LocalAttempt| {
        floor.zip(attempt.ended).is_some_and(|(boundary, ended)| {
            ended.by.checked_add_signed(clock_uncertainty)
                .and_then(|at| at.checked_add_signed(PERIOD_END_RESOLUTION))
                .is_some_and(|at| at <= boundary)
        })
    };
    let mine = inputs.attempts.iter().filter(|a| {
        a.provider_id == snapshot.provider_id
            && a.account_scope_ref == snapshot.account_scope_ref
            && a.window_key == window.window_key
    });
    for attempt in mine {
        // Out of period first: an earlier period's row in a stale unit says
        // nothing about this period.
        if earlier_period(attempt) {
            continue;
        }
        if attempt.unit != window.unit {
            return None;
        }
        if !seen.insert((attempt.request_id, attempt.ledger_commit)) { return None; }
        let charge = attempt.charge()?;
        let proof = snapshot.covered_through.map(|c| c.local_ledger_commit);
        let covered = proof.is_some_and(|c| c.ledger_id == attempt.ledger_commit.ledger_id
            && attempt.ledger_commit.seq <= c.seq);
        let identified = inputs.local_ledger_commit.is_some_and(|head|
            head.ledger_id == attempt.ledger_commit.ledger_id && attempt.ledger_commit.seq <= head.seq);
        if !identified {
            accounted.push(AccountedAttempt { request_id: attempt.request_id, ledger_commit: attempt.ledger_commit,
                cost_upper: charge.upper, covered });
        }
        match proof {
            Some(c) if c.ledger_id == attempt.ledger_commit.ledger_id => {
                if attempt.ledger_commit.seq > c.seq {
                    total = total.checked_add(charge)?;
                }
            }
            _ => total = total.checked_add(Range::new(0.0, charge.upper)?)?,
        }
    }
    Some((total, accounted))
}

pub fn forecast(
    snapshot: &QuotaSnapshot,
    inputs: &ForecastInputs,
    assumptions: &HashMap<String, WindowAssumptions>,
    now: DateTime<Utc>,
    options: ForecastOptions,
) -> QuotaForecast {
    let freshness = snapshot.freshness(now, options.ttl);
    let source_validity = match freshness {
        // `freshness` includes age == ttl. Chrono timestamps have nanosecond
        // precision, so use the following instant as the exclusive bound.
        Freshness::Fresh => snapshot.observed_at.checked_add_signed(options.ttl)
            .and_then(|at| at.checked_add_signed(chrono::Duration::nanoseconds(1)))
            .map_or(SourceValidity::Unknown, |exclusive| SourceValidity::FreshUntil { exclusive }),
        Freshness::Stale if options.stale == StaleUse::LastKnown => SourceValidity::LastKnown,
        _ => SourceValidity::Unknown,
    };
    let windows: Vec<WindowForecast> = snapshot
        .windows
        .iter()
        .map(|window| {
            let assume = assumptions.get(&window.window_key).copied().unwrap_or_default();
            let remaining = window.remaining_range();
            // Reconciled remaining can be zero because of a local capacity or
            // usage value. Require an independent all-provider proof as well:
            // either reported remaining or both reported capacity and usage.
            let reported_remaining_empty = window.remaining.is_some_and(|reading|
                reading.basis == Basis::ProviderReported
                    && reading.range().is_some_and(|range| range.upper == 0.0));
            let reported_usage_empty = match (window.capacity, window.used) {
                (Some(capacity), Some(used)) if capacity.basis == Basis::ProviderReported
                    && used.basis == Basis::ProviderReported => capacity.range().zip(used.range())
                        .and_then(|(capacity, used)| capacity.checked_sub(used))
                        .is_some_and(|range| range.upper == 0.0),
                _ => false,
            };
            let provider_exhaustion = if matches!(snapshot.source_kind,
                SourceKind::ApiHeaders | SourceKind::AdminApi | SourceKind::CliStatusline | SourceKind::CliUi)
                && window.enforcement == Enforcement::ProviderHardLimit
                && remaining.is_some_and(|range| range.upper == 0.0)
                && (reported_remaining_empty || reported_usage_empty)
            {
                ProviderExhaustionEvidence::ReportedEmpty
            } else {
                ProviderExhaustionEvidence::Unknown
            };
            // The floor only divides periods when this reading announces a
            // later period end than the floor itself.
            let floor = inputs.period_floors.get(&window.window_key).copied()
                .filter(|_| period_floor_applies(snapshot, window))
                .filter(|floor| window.resets_at.is_some_and(|ends| ends > *floor));
            // A floor that had not passed (with the clock uncertainty) when
            // the reading was taken is not evidence of a finished period: the
            // inputs are inconsistent and the own cost is unknown.
            let floor_valid = floor.is_none_or(|floor| options.clock_uncertainty >= chrono::Duration::zero()
                && floor.checked_add_signed(options.clock_uncertainty).is_some_and(|at| at <= snapshot.observed_at));
            let (own, accounted_attempts) = match floor_valid
                .then(|| unreflected(snapshot, window, inputs, floor, options.clock_uncertainty))
                .flatten()
            {
                Some((cost, attempts)) => (Some(cost), attempts),
                None => (None, Vec::new()),
            };
            let external = match snapshot.attribution {
                Attribution::Exclusive => Some(Range::zero()),
                _ => assume.external,
            };
            let planning = match freshness {
                Freshness::Fresh => plan(window, remaining, own, external, assume, now),
                Freshness::Stale if options.stale == StaleUse::LastKnown => {
                    plan(window, remaining, own, external, assume, now)
                }
                Freshness::Stale => unknown("reading is stale and the policy refuses stale readings"),
                Freshness::Unknown => unknown("reading time cannot be trusted at now"),
            };
            WindowForecast {
                window_key: window.window_key.clone(),
                unit: window.unit.clone(),
                remaining,
                provider_exhaustion,
                unreflected_own_cost: own,
                external_cost: external,
                assumptions: assume,
                accounted_attempts,
                period_floor: floor,
                basis: freshness,
                planning,
            }
        })
        .collect();
    // How far the recorded evidence itself reaches: the nearest period end or
    // bucket refill still ahead. Nothing is claimed past it.
    let horizon = snapshot
        .windows
        .iter()
        .flat_map(|window| [window.resets_at, window.replenishes_by].into_iter().flatten())
        .filter_map(|boundary| {
            let remaining = boundary - now;
            (remaining > chrono::Duration::zero()).then_some(remaining)
        })
        .min();
    let confidence = confidence_of(snapshot, freshness, &windows);
    QuotaForecast {
        forecast_id: EntityId::new(),
        based_on_snapshot: snapshot.snapshot_id,
        provider_id: snapshot.provider_id.clone(),
        account_scope_ref: snapshot.account_scope_ref.clone(),
        computed_at: now,
        freshness,
        source_validity,
        options,
        cost_model_version: None,
        horizon,
        confidence,
        local_ledger_commit: inputs.local_ledger_commit,
        windows,
        unobserved: snapshot.absent_windows.clone(),
    }
}

/// Derive the plan's confidence from the recorded reading only: how the
/// figures were obtained, how fresh they are, and who else shares the account.
fn confidence_of(snapshot: &QuotaSnapshot, freshness: Freshness, windows: &[WindowForecast]) -> Confidence {
    if windows.is_empty()
        || snapshot.observation_status != ObservationStatus::Available
        || freshness == Freshness::Unknown
        || windows
            .iter()
            .any(|window| matches!(&window.planning, Planning::Unknown { .. }))
    {
        return Confidence::Unknown;
    }
    let provider_reported = snapshot.windows.iter().all(|window| {
        let remaining = window
            .remaining
            .is_some_and(|reading| reading.basis == Basis::ProviderReported);
        let capacity_and_usage = window
            .capacity
            .is_some_and(|capacity| capacity.basis == Basis::ProviderReported)
            && window
                .used
                .is_some_and(|used| used.basis == Basis::ProviderReported);
        remaining || capacity_and_usage
    });
    match freshness {
        Freshness::Fresh
            if provider_reported && snapshot.attribution == Attribution::Exclusive =>
        {
            Confidence::High
        }
        Freshness::Fresh => Confidence::Medium,
        // Last-known evidence can still plan, but it cannot establish the
        // current balance; it is never reported as high confidence.
        Freshness::Stale => Confidence::Low,
        Freshness::Unknown => Confidence::Unknown,
    }
}

fn unknown(reason: &str) -> Planning {
    Planning::Unknown { reason: reason.into() }
}

fn net_budget(remaining: Range, own: Range, external: Range, assume: WindowAssumptions) -> Option<Range> {
    remaining.checked_sub(own)?
        .checked_sub(external)?
        .checked_sub(Range::point(assume.reserve)?)?
        .checked_sub(Range::point(assume.margin)?)
}

fn plan(
    window: &QuotaWindow,
    remaining: Option<Range>,
    own: Option<Range>,
    external: Option<Range>,
    assume: WindowAssumptions,
    now: DateTime<Utc>,
) -> Planning {
    if !assume.valid() {
        return unknown("invalid planning assumption");
    }
    match window.kind {
        WindowKind::TokenBucket => {
            return match (remaining, own, external) {
                (Some(r), Some(o), Some(e)) => match net_budget(r, o, e, assume) {
                    Some(remaining) => Planning::Replenishing { remaining, refill_by: window.replenishes_by },
                    None => unknown("bucket arithmetic overflow or inconsistent interval"),
                },
                _ => unknown("bucket remaining, own usage, or shared external usage unknown"),
            };
        }
        WindowKind::Fixed | WindowKind::Rolling | WindowKind::Calendar => {}
        WindowKind::Unknown => return unknown("window kind unknown; no period formula applies"),
    }
    let Some(resets_at) = window.resets_at else {
        return unknown("no period end observed");
    };
    let duration = resets_at - now;
    if duration <= chrono::Duration::zero() {
        return unknown("period ended; awaiting a new observation");
    }
    // An upper time bound keeps the resulting spending rate conservative;
    // preserve subsecond duration instead of truncating it to whole seconds.
    let fraction = duration.subsec_nanos() as f64 / 1_000_000_000.0;
    let fraction_upper = if fraction > 0.0 { fraction.next_up() } else { 0.0 };
    let Some(seconds_upper) = outward_sum(duration.num_seconds() as f64, fraction_upper, true) else {
        return unknown("period duration cannot be represented");
    };
    let hours = (seconds_upper / 3600.0).next_up();
    let Some(r) = remaining else { return unknown("remaining unknown") };
    let Some(u) = own else { return unknown("own usage in this unit unknown") };
    let Some(e) = external else { return unknown("shared account without an external usage assumption") };
    let Some(net) = net_budget(r, u, e, assume) else { return unknown("period planning arithmetic overflow") };
    let available = net.lower;
    let rate = available / hours;
    let per_hour = if rate > 0.0 && rate.is_finite() { rate.next_down() } else { rate };
    if !available.is_finite() || !per_hour.is_finite() {
        return unknown("period planning arithmetic overflow");
    }
    Planning::Period { available, per_hour, resets_at }
}
