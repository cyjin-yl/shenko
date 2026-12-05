//! The control framework's resident burden is measured, not asserted
//! (SPEC §1/§2/§7, R011).
//!
//! The kernel stays outside the sandbox and small; this case holds it to a
//! bounded resident cost for a real supervisor with installed plugins, and
//! writes the measured numbers as a receipt so the figure in the evidence
//! report is an observation rather than a claim.

use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::{Context, Plugin};
use shenko_kernel::{Supervisor, resident_bytes};
use shenko_types::ids::RuntimeGeneration;

/// One plugin that does nothing but prove it was applied.
struct Trivial {
    applied: Arc<AtomicUsize>,
}

impl Plugin for Trivial {
    type Config = ();
    type Input = ();
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn prepare(&self, (): ()) -> Result<(), Infallible> {
        Ok(())
    }

    async fn apply(&self, _ctx: Context, (): &()) -> Result<(), std::io::Error> {
        self.applied.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A generous ceiling: the point is that the framework's own resident cost is
/// measured and bounded, not that it is free.
const GROWTH_CEILING_BYTES: u64 = 64 * 1024 * 1024;
const PLUGINS: usize = 16;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_control_framework_reports_a_bounded_resident_burden() {
    let Some(before) = resident_bytes() else {
        eprintln!("this platform exposes no resident accounting; no measurement is claimed here");
        return;
    };
    let supervisor = Supervisor::new(RuntimeGeneration::new("resident-footprint"));
    supervisor
        .publish_services()
        .await
        .expect("runtime services publish");
    let applied = Arc::new(AtomicUsize::new(0));
    let mut fibers = Vec::new();
    for _ in 0..PLUGINS {
        fibers.push(
            supervisor
                .spawn(
                    Trivial {
                        applied: Arc::clone(&applied),
                    },
                    (),
                )
                .await
                .expect("plugin spawns"),
        );
    }
    assert_eq!(
        applied.load(Ordering::SeqCst),
        PLUGINS,
        "every plugin applied"
    );
    let after = resident_bytes().expect("resident accounting stays readable");
    let growth = after.saturating_sub(before);
    for fiber in &fibers {
        supervisor
            .uninstall(fiber)
            .await
            .expect("plugin uninstalls");
    }
    supervisor.stop().await.expect("supervisor stops");
    let stopped = resident_bytes().expect("resident accounting stays readable");

    eprintln!(
        "resident-burden: before={before} after={after} growth={growth} stopped={stopped} plugins={PLUGINS}"
    );
    // The receipt is best effort: a missing evidence directory must never turn
    // a measurement into a failure.
    let receipt = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.ci/evidence/kernel");
    let _ = std::fs::create_dir_all(receipt);
    let _ = std::fs::write(
        std::path::Path::new(receipt).join("resident-footprint.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "schema_version": 1,
            "measurement": "process resident set size from /proc/self/status VmRSS",
            "plugins": PLUGINS,
            "resident_bytes_before": before,
            "resident_bytes_after_install": after,
            "resident_bytes_growth": growth,
            "resident_bytes_after_stop": stopped,
            "growth_ceiling_bytes": GROWTH_CEILING_BYTES,
        }))
        .expect("receipt serializes"),
    );

    assert!(
        growth < GROWTH_CEILING_BYTES,
        "{PLUGINS} trivial plugins grew the resident set by {growth} bytes"
    );
}
