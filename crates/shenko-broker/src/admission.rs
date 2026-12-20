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
            max,
            provenance,
        }
    }

    pub fn try_admit(&self) -> Option<AdmissionGuard> {
        self.active
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                (current < self.admission_limit()).then_some(current + 1)
            })
            .ok()
            .map(|_| AdmissionGuard {
                counter: Arc::clone(&self.active),
                released: false,
            })
    }

    /// An armed request recovered without terminal evidence is already debt,
    /// not a new admission. It may exceed the configured cap and blocks new
    /// work until the original request is reconciled.
    pub(crate) fn recover_unknown(&self) -> AdmissionGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        AdmissionGuard {
            counter: Arc::clone(&self.active),
            released: false,
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    /// An armed request recovered without terminal evidence is debt: its
    /// retained charge occupies the slot, and only matching evidence returns
    /// it. A local cancellation without evidence never does.
    #[test]
    fn retained_unknown_debt_blocks_dispatch_until_evidence_releases_it() {
        let controller = AdmissionController::new(1);
        let debt = controller.recover_unknown();
        assert_eq!(controller.active_count(), 1);
        assert!(
            controller.try_admit().is_none(),
            "a retained unknown charge blocks the dispatch slot"
        );
        debt.release_terminal();
        assert_eq!(controller.active_count(), 0, "evidence returns the charge");
        let worker = controller.try_admit().expect("release restores dispatch");
        assert_eq!(controller.active_count(), 1);
        worker.release_never_dispatched();
        assert_eq!(controller.active_count(), 0);
    }

    /// The gate counts every retained charge exactly: full cap denies, one
    /// release frees one slot, and the cap holds again after reuse.
    #[test]
    fn the_configured_cap_counts_every_retained_charge_exactly() {
        let controller = AdmissionController::new(2);
        let first = controller.try_admit().expect("first slot");
        let second = controller.try_admit().expect("second slot");
        assert!(controller.try_admit().is_none(), "two retained charges fill the cap");
        first.release_terminal();
        let third = controller.try_admit().expect("a released slot is reusable");
        assert!(controller.try_admit().is_none(), "the cap holds again after reuse");
        second.release_terminal();
        third.release_terminal();
        assert_eq!(controller.active_count(), 0);
    }
}
