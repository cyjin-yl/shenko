use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

pub const NOMINAL_FLOWS: u64 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityPool {
    Compute,
    /// The context residency pool. It is separate from compute: one context
    /// may stay resident while another generation runs.
    ContextKv,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapacityProvenance {
    /// Observed from the backend itself.
    Measured,
    Configured,
    Estimated,
    Unknown,
}

/// A software compute budget, not evidence of physical KV residency or four
/// measured backend streams. Unknown physical discovery remains distinguishable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapacitySnapshot {
    pub pool: CapacityPool,
    pub value: Option<u64>,
    pub provenance: CapacityProvenance,
}

#[derive(Clone)]
pub struct AdmissionController {
    active: Arc<AtomicU64>,
    /// Retained unknown-outcome charges inside `active`. They no longer
    /// occupy an admission slot: the dispatch gate excludes them, so a debt
    /// whose original receipt is sealed `Unknown` on a shared engine — where
    /// in-flight requests from other clients never let the idle-evidence
    /// probe report zero — cannot wedge the domain forever. Mirrors the
    /// domain's quarantine ledger, which pushes and reconciles it 1:1.
    unknown: Arc<AtomicU64>,
    max: u64,
    provenance: CapacityProvenance,
}

impl AdmissionController {
    pub fn new(max: u64) -> Self {
        Self::with_provenance(max, CapacityProvenance::Configured)
    }

    pub fn nominal() -> Self {
        Self::with_provenance(NOMINAL_FLOWS, CapacityProvenance::Estimated)
    }

    pub(crate) fn with_provenance(max: u64, provenance: CapacityProvenance) -> Self {
        Self {
            active: Arc::new(AtomicU64::new(0)),
            unknown: Arc::new(AtomicU64::new(0)),
            max,
            provenance,
        }
    }

    pub fn try_admit(&self) -> Option<AdmissionGuard> {
        self.active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                let worker_occupied =
                    current.saturating_sub(self.unknown.load(Ordering::SeqCst));
                (worker_occupied < self.admission_limit()).then_some(current + 1)
            })
            .ok()
            .map(|_| AdmissionGuard {
                counter: Arc::clone(&self.active),
                released: false,
            })
    }

    /// An armed request recovered without terminal evidence is already debt,
    /// not a new admission. The retained charge may exceed the configured
    /// cap, but it does not occupy a dispatch slot: new work proceeds while
    /// the debt awaits reconciliation or engine-idle evidence.
    pub(crate) fn recover_unknown(&self) -> AdmissionGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        AdmissionGuard {
            counter: Arc::clone(&self.active),
            released: false,
        }
    }

    /// Mirror one push of the domain's quarantine ledger so the gate can
    /// exclude unknown charges without reading the ledger itself.
    pub(crate) fn quarantine_charge(&self) {
        self.unknown.fetch_add(1, Ordering::SeqCst);
    }

    /// Mirror one removal of the domain's quarantine ledger.
    pub(crate) fn release_charge(&self) {
        self.unknown
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_sub(1))
            })
            .ok();
    }

    pub(crate) fn unknown_count(&self) -> u64 {
        self.unknown.load(Ordering::SeqCst)
    }

    pub fn active_count(&self) -> u64 {
        self.active.load(Ordering::SeqCst)
    }

    pub fn capacity(&self) -> CapacitySnapshot {
        CapacitySnapshot {
            pool: CapacityPool::Compute,
            value: Some(self.max),
            provenance: self.provenance,
        }
    }

    /// The enforced limit. Estimated capacity keeps 25% headroom; measured
    /// and configured capacity retain their declared hard limit.
    pub fn admission_limit(&self) -> u64 {
        match self.provenance {
            CapacityProvenance::Estimated if self.max > 0 => (((self.max as u128 * 3) / 4) as u64).max(1),
            _ => self.max,
        }
    }
}

pub struct AdmissionGuard {
    counter: Arc<AtomicU64>,
    released: bool,
}

impl AdmissionGuard {
    /// Release only after matching provider/backend terminal evidence.
    pub fn release_terminal(self) {
        self.release_with_evidence();
    }

    /// Release a reservation that was positively never dispatched. This is a
    /// separate proof from a remote request becoming terminal.
    pub fn release_never_dispatched(self) {
        self.release_with_evidence();
    }

    /// 已观察到引擎无在途计算。原始推理的结果仍由持久回执决定。
    pub(crate) fn release_idle_compute(self) { self.release_with_evidence(); }

    fn release_with_evidence(mut self) {
        self.released = true;
    }
}

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        if self.released {
            self.counter.fetch_sub(1, Ordering::SeqCst);
        }
        // Dropping a guard without evidence deliberately retains occupancy:
        // local cancellation is not proof that the remote request stopped.
    }
}
