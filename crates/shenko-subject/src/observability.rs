//! Bounded, rate-limited observation of the subject path.
//!
//! Production opens `SHENKO_LOG=info,...`, so anything the subject does that
//! only logs at debug is invisible, while an unthrottled INFO on a path that
//! can iterate every 80 ms floods the journal. Both problems live here: a log
//! site writes at most one line per interval, and a wait that would otherwise
//! block forever reports itself and returns a retryable outcome.
//!
//! Nothing in this module decides what the subject does. It reports; it never
//! cancels the runtime, asks for a recovery, or seals/dispatches anything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// The subject-path log sites a silent spin would otherwise flood. Each site
/// keeps its own clock, so one busy loop reports once per interval per site
/// instead of once per iteration.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum LogSite {
    /// The S0 projection found the ledger observation had already moved.
    ProjectionMoved,
    /// The Store refused the S0 CAS because the source had moved.
    SnapshotMoved,
    /// The owned preparer reported that the ledger moved under it.
    ObservationMoved,
    /// A step entered preparation and no candidate was available yet.
    Preparing,
}

impl LogSite {
    pub(crate) const COUNT: usize = 4;
}

/// One log site's interval state.
struct Site {
    last: Option<Instant>,
    suppressed: u64,
}

impl Site {
    fn new() -> Self {
        Self { last: None, suppressed: 0 }
    }

    /// True when `now` opens a new interval for this site; otherwise the line
    /// is counted as suppressed and dropped.
    fn admits(&mut self, now: Instant, interval: Duration) -> bool {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < interval => {
                self.suppressed += 1;
                false
            }
            _ => {
                self.last = Some(now);
                true
            }
        }
    }

    fn take_suppressed(&mut self) -> u64 {
        std::mem::take(&mut self.suppressed)
    }
}

/// One line per site per interval, carrying the suppressed count.
pub(crate) struct SubjectLogThrottle {
    interval: Duration,
    sites: [Site; LogSite::COUNT],
}

impl SubjectLogThrottle {
    pub(crate) fn every(interval: Duration) -> Self {
        Self { interval, sites: std::array::from_fn(|_| Site::new()) }
    }

    pub(crate) fn from_env() -> Self {
        Self::every(env_ms(LOG_THROTTLE_ENV).unwrap_or(Duration::from_millis(DEFAULT_LOG_THROTTLE_MS)))
    }

    /// `Some(suppressed)` when one line for `site` may be written at `now`,
    /// reporting how many lines this interval already dropped.
    pub(crate) fn admit(&mut self, site: LogSite, now: Instant) -> Option<u64> {
        let site = &mut self.sites[site as usize];
        site.admits(now, self.interval).then(|| site.take_suppressed())
    }
}

/// `SHENKO_SUBJECT_LOG_THROTTLE_MS`: the minimum gap between two lines of one
/// site. The idle round defaults to 80 ms, so five seconds keeps a shared
/// journal readable while still making a spin visible.
pub const LOG_THROTTLE_ENV: &str = "SHENKO_SUBJECT_LOG_THROTTLE_MS";
pub const DEFAULT_LOG_THROTTLE_MS: u64 = 5_000;

/// Wall-time bound for one wait on the owned context preparer.
///
/// The preparer's heavy work runs on `spawn_blocking`, and `JoinHandle::abort`
/// cannot preempt a blocking task, so an unbounded wait is an unbounded blind
/// spot: nothing observes that the subject is waiting, and nothing ever ends
/// the wait. This deadline ends the *wait*, not the worker and not the
/// runtime. It never cancels the runtime, never calls `request_recovery`, and
/// never seals or dispatches anything; the durable step is unchanged, so the
/// outer loop simply runs the same step again.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ContextPreparerWatchdog {
    /// How long one wait may block before it reports.
    pub(crate) timeout: Duration,
    /// Extra delay before the outer loop re-runs the step, doubling up to
    /// `backoff_cap`. Reset as soon as a wait settles.
    pub(crate) backoff: Duration,
    pub(crate) backoff_cap: Duration,
}

impl Default for ContextPreparerWatchdog {
    fn default() -> Self {
        Self {
            timeout: Duration::from_millis(DEFAULT_PREPARER_TIMEOUT_MS),
            backoff: Duration::from_millis(DEFAULT_PREPARER_BACKOFF_MS),
            backoff_cap: Duration::from_millis(DEFAULT_PREPARER_BACKOFF_MAX_MS),
        }
    }
}

impl ContextPreparerWatchdog {
    pub(crate) fn from_env() -> Self {
        Self {
            timeout: env_ms(PREPARER_TIMEOUT_ENV).unwrap_or_else(|| Self::default().timeout),
            backoff: env_ms(PREPARER_BACKOFF_ENV).unwrap_or_else(|| Self::default().backoff),
            backoff_cap: env_ms(PREPARER_BACKOFF_MAX_ENV).unwrap_or_else(|| Self::default().backoff_cap),
        }
    }

    /// The delay to apply now, given the delay the previous expiry applied.
    pub(crate) fn next_backoff(&self, current: Duration) -> Duration {
        if current.is_zero() {
            self.backoff
        } else {
            current.saturating_mul(2).min(self.backoff_cap)
        }
    }
}

/// `SHENKO_SUBJECT_CONTEXT_PREPARER_TIMEOUT_MS`: one wait's bound, 10 minutes
/// by default. Generous on purpose — a healthy preparer finishes in
/// milliseconds, and a tight bound would only turn slow hardware into a
/// retry loop.
pub const PREPARER_TIMEOUT_ENV: &str = "SHENKO_SUBJECT_CONTEXT_PREPARER_TIMEOUT_MS";
pub const DEFAULT_PREPARER_TIMEOUT_MS: u64 = 600_000;

/// `SHENKO_SUBJECT_CONTEXT_PREPARER_BACKOFF_MS` and its ceiling: the delay
/// between an expiry and the outer loop re-running the same step.
pub const PREPARER_BACKOFF_ENV: &str = "SHENKO_SUBJECT_CONTEXT_PREPARER_BACKOFF_MS";
pub const PREPARER_BACKOFF_MAX_ENV: &str = "SHENKO_SUBJECT_CONTEXT_PREPARER_BACKOFF_MAX_MS";
pub const DEFAULT_PREPARER_BACKOFF_MS: u64 = 1_000;
pub const DEFAULT_PREPARER_BACKOFF_MAX_MS: u64 = 30_000;

fn env_ms(name: &str) -> Option<Duration> {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
}

/// Default bounded sliding window for committed-step reasoning telemetry.
pub const DEFAULT_REASONING_WINDOW: usize = 64;

#[derive(Clone, Copy, Debug)]
struct ReasoningSample {
    has_reasoning: bool,
    is_tool_calls: bool,
}

/// Point-in-time summary of the bounded committed-step reasoning window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReasoningWindowSnapshot {
    pub(crate) window_steps: usize,
    pub(crate) window_capacity: usize,
    pub(crate) window_empty: usize,
    pub(crate) window_tool_calls: usize,
    pub(crate) window_tool_calls_empty: usize,
    pub(crate) total_steps: u64,
    pub(crate) total_empty: u64,
}

impl ReasoningWindowSnapshot {
    pub(crate) fn window_empty_rate(&self) -> f64 {
        if self.window_steps == 0 {
            0.0
        } else {
            self.window_empty as f64 / self.window_steps as f64
        }
    }

    pub(crate) fn window_tool_calls_empty_rate(&self) -> f64 {
        if self.window_tool_calls == 0 {
            0.0
        } else {
            self.window_tool_calls_empty as f64 / self.window_tool_calls as f64
        }
    }
}

/// Fixed-capacity O(1) in-memory sliding window tracking empty-reasoning rates
/// across recently committed subject steps (zero SQLite scans, zero schema).
#[derive(Debug)]
pub(crate) struct ReasoningWindowTracker {
    capacity: usize,
    samples: VecDeque<ReasoningSample>,
    window_empty: usize,
    window_tool_calls: usize,
    window_tool_calls_empty: usize,
    total_steps: u64,
    total_empty: u64,
}

impl Default for ReasoningWindowTracker {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_REASONING_WINDOW)
    }
}

impl ReasoningWindowTracker {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            capacity,
            samples: VecDeque::with_capacity(capacity),
            window_empty: 0,
            window_tool_calls: 0,
            window_tool_calls_empty: 0,
            total_steps: 0,
            total_empty: 0,
        }
    }

    pub(crate) fn record(
        &mut self,
        has_reasoning: bool,
        stop_reason: &str,
    ) -> ReasoningWindowSnapshot {
        let is_tool_calls = matches!(stop_reason, "tool_calls" | "tool_use" | "function_call");
        if self.samples.len() == self.capacity
            && let Some(evicted) = self.samples.pop_front()
        {
            if !evicted.has_reasoning {
                self.window_empty = self.window_empty.saturating_sub(1);
            }
            if evicted.is_tool_calls {
                self.window_tool_calls = self.window_tool_calls.saturating_sub(1);
                if !evicted.has_reasoning {
                    self.window_tool_calls_empty =
                        self.window_tool_calls_empty.saturating_sub(1);
                }
            }
        }
        self.samples.push_back(ReasoningSample {
            has_reasoning,
            is_tool_calls,
        });
        self.total_steps = self.total_steps.saturating_add(1);
        if !has_reasoning {
            self.window_empty += 1;
            self.total_empty = self.total_empty.saturating_add(1);
        }
        if is_tool_calls {
            self.window_tool_calls += 1;
            if !has_reasoning {
                self.window_tool_calls_empty += 1;
            }
        }
        ReasoningWindowSnapshot {
            window_steps: self.samples.len(),
            window_capacity: self.capacity,
            window_empty: self.window_empty,
            window_tool_calls: self.window_tool_calls,
            window_tool_calls_empty: self.window_tool_calls_empty,
            total_steps: self.total_steps,
            total_empty: self.total_empty,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A monotonic base with offsets in milliseconds, so a test never sleeps
    /// and never depends on wall-clock time.
    fn clock() -> impl Fn(u64) -> Instant {
        let base = Instant::now();
        move |offset_ms: u64| base + Duration::from_millis(offset_ms)
    }

    #[test]
    fn each_site_reports_one_line_per_interval_with_a_suppressed_count() {
        let at = clock();
        let mut throttle = SubjectLogThrottle::every(Duration::from_millis(100));
        assert_eq!(throttle.admit(LogSite::Preparing, at(0)), Some(0));
        for offset in 1..5 {
            assert_eq!(throttle.admit(LogSite::Preparing, at(offset)), None);
        }
        // A suppressed line is not lost: the next emitted line carries the count.
        assert_eq!(throttle.admit(LogSite::Preparing, at(100)), Some(4));
        assert_eq!(throttle.admit(LogSite::Preparing, at(101)), None);
        // Sites are independent, so a busy one never mutes another.
        assert_eq!(throttle.admit(LogSite::ObservationMoved, at(1)), Some(0));
        assert_eq!(throttle.admit(LogSite::ProjectionMoved, at(1)), Some(0));
        assert_eq!(throttle.admit(LogSite::SnapshotMoved, at(1)), Some(0));
    }

    #[test]
    fn an_open_interval_never_re_reports_the_same_site() {
        let at = clock();
        let mut never = SubjectLogThrottle::every(Duration::MAX);
        assert_eq!(never.admit(LogSite::Preparing, at(0)), Some(0));
        assert_eq!(never.admit(LogSite::Preparing, at(1_000_000_000)), None);
    }

    #[test]
    fn watchdog_backoff_doubles_from_its_base_and_stops_at_the_cap() {
        let watchdog = ContextPreparerWatchdog {
            timeout: Duration::from_millis(50),
            backoff: Duration::from_millis(10),
            backoff_cap: Duration::from_millis(40),
        };
        let first = watchdog.next_backoff(Duration::ZERO);
        assert_eq!(first, Duration::from_millis(10));
        assert_eq!(watchdog.next_backoff(first), Duration::from_millis(20));
        assert_eq!(watchdog.next_backoff(Duration::from_millis(20)), Duration::from_millis(40));
        assert_eq!(watchdog.next_backoff(Duration::from_millis(40)), Duration::from_millis(40));
    }

    #[test]
    fn watchdog_defaults_are_the_generous_production_values() {
        let watchdog = ContextPreparerWatchdog::from_env();
        assert_eq!(watchdog.timeout, Duration::from_millis(DEFAULT_PREPARER_TIMEOUT_MS));
        assert_eq!(watchdog.backoff, Duration::from_millis(DEFAULT_PREPARER_BACKOFF_MS));
        assert_eq!(watchdog.backoff_cap, Duration::from_millis(DEFAULT_PREPARER_BACKOFF_MAX_MS));
    }

    #[test]
    fn an_unset_or_unparsable_environment_value_has_no_override() {
        assert_eq!(env_ms("SHENKO_SUBJECT_UNSET_INTERVAL"), None);
    }

    #[test]
    fn reasoning_window_tracker_is_bounded_and_tracks_tool_call_empty_rates() {
        let mut tracker = ReasoningWindowTracker::with_capacity(4);
        let s1 = tracker.record(true, "tool_calls");
        assert_eq!((s1.window_steps, s1.window_empty, s1.window_tool_calls, s1.window_tool_calls_empty), (1, 0, 1, 0));
        let s2 = tracker.record(false, "tool_calls");
        assert_eq!((s2.window_steps, s2.window_empty, s2.window_tool_calls, s2.window_tool_calls_empty), (2, 1, 2, 1));
        assert!((s2.window_empty_rate() - 0.5).abs() < f64::EPSILON);
        assert!((s2.window_tool_calls_empty_rate() - 0.5).abs() < f64::EPSILON);
        let _ = tracker.record(true, "stop");
        let _ = tracker.record(true, "tool_calls");
        // 5th sample evicts s1 (present tool_calls); window stays bounded at 4.
        let s5 = tracker.record(false, "tool_calls");
        assert_eq!(s5.window_steps, 4);
        assert_eq!(s5.window_capacity, 4);
        assert_eq!(s5.window_empty, 2);
        assert_eq!(s5.window_tool_calls, 3);
        assert_eq!(s5.window_tool_calls_empty, 2);
        assert_eq!(s5.total_steps, 5);
        assert_eq!(s5.total_empty, 2);
    }
}