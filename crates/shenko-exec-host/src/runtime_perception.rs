//! Recurring passive observations by the sources this build ships: the
//! installed cognition catalogue and this host's clock. Acquisition and
//! archival belong to one retained preparation worker; S0 only selects
//! already prepared facts for its independently read revision.
use std::{sync::Arc, time::{Duration, Instant}};

use anyhow::Result;
use shenko_awareness_core::{
    CognitionCatalog, HOST_CLOCK, HostClockSource, INSTALLATION_UNITS, InstallationFactsSource,
    PerceptionBinding, PerceptionObserver, PerceptionSourceId, RUNTIME_ENVIRONMENT,
    RuntimeEnvironmentSource,
};
use shenko_kernel::preparation::{ContextPreparation, PreparationCancellation};
use shenko_types::ids::EntityId;
use tokio::sync::oneshot;

// External Node writers have no local change notification. Skip missed ticks
// and keep a single original blocking worker, never overlapping archive batches.
// This is only how often due sources are checked; each has its own cadence.
const OBSERVATION_REFRESH: Duration = Duration::from_millis(250);
// The catalogue summary reads every installed unit and every retained version
// under the shared Node mutex that installation, admission and the compat
// watchers also take. Four full reads a second (345,600 a day, growing with
// retained versions) bought nothing: an installation summary five seconds old
// is still current for a passive reading, and the subject sees its own
// installs through their results.
const INSTALLATION_REFRESH: Duration = Duration::from_secs(5);
// The clock archives every reading (`HostClockSource`), so it is read on its
// own cadence: 1,440 archived readings a day instead of 345,600. A reading up
// to a minute old still dates input that waited hours.
const CLOCK_REFRESH: Duration = Duration::from_secs(60);

type BuildSource = fn(&CognitionCatalog, PerceptionBinding) -> Result<Arc<dyn PerceptionObserver>>;

/// One shipped unit this worker speaks for, and its exact registration.
struct ShippedSource {
    unit_id: &'static str,
    build: BuildSource,
    refresh: Duration,
    installed: Option<(PerceptionBinding, EntityId)>,
    next: Option<Instant>,
}
impl ShippedSource {
    fn new(unit_id: &'static str, build: BuildSource, refresh: Duration) -> Self {
        Self { unit_id, build, refresh, installed: None, next: None }
    }

    /// `fact` is the current installation of this source's unit.
    fn reconcile(&mut self, catalog: &CognitionCatalog, fact: Option<&shenko_node::InstalledUnitFact>) -> Result<()> {
        let wanted = fact.filter(|fact| fact.enabled
            && fact.kind == shenko_node::UnitKind::Perception
            && fact.unit_id == self.unit_id).map(PerceptionBinding::of);
        if self.installed.as_ref().map(|(binding, _)| binding) == wanted.as_ref() {
            return Ok(());
        }
        if let Some((_, id)) = self.installed.take() {
            catalog.perception().unbind(id);
        }
        if let Some(binding) = wanted {
            let source = (self.build)(catalog, binding.clone())?;
            // Strict collision admission: a duplicate owner is not silently
            // adopted, and retirement can only withdraw the ID created here.
            let id = catalog.perception().bind_source(
                binding.clone(), PerceptionSourceId::builtin(), source)?;
            self.installed = Some((binding, id));
        }
        Ok(())
    }
}

/// Exact registrations created by this worker, never another owner's source.
struct ShippedSourceRegistrations {
    catalog: Arc<CognitionCatalog>,
    sources: Vec<ShippedSource>,
}
impl ShippedSourceRegistrations {
    fn new(catalog: Arc<CognitionCatalog>) -> Self {
        let sources = vec![
            ShippedSource::new(INSTALLATION_UNITS, |catalog, binding| Ok(Arc::new(
                InstallationFactsSource::new(Arc::clone(catalog.node()), binding)?)), INSTALLATION_REFRESH),
            ShippedSource::new(HOST_CLOCK, |catalog, binding| Ok(Arc::new(
                HostClockSource::new(Arc::clone(catalog.node()), binding)?)), CLOCK_REFRESH),
            ShippedSource::new(RUNTIME_ENVIRONMENT, |catalog, binding| Ok(Arc::new(
                RuntimeEnvironmentSource::new(Arc::clone(catalog.node()), binding)?)), INSTALLATION_REFRESH),
        ];
        Self { catalog, sources }
    }
}
impl Drop for ShippedSourceRegistrations {
    fn drop(&mut self) {
        for source in &mut self.sources {
            if let Some((_, id)) = source.installed.take() {
                self.catalog.perception().unbind(id);
            }
        }
    }
}

pub struct RuntimePerceptionPlugin;
impl cordis_core::Plugin for RuntimePerceptionPlugin {
    type Config = Arc<CognitionCatalog>;
    type Input = Self::Config;
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::io::Error;
    fn name(&self) -> std::borrow::Cow<'_, str> { "runtime-perception-sources".into() }
    fn prepare(&self, catalog: Self::Config) -> std::result::Result<Self::Input, Self::PrepareError> {
        Ok(catalog)
    }
    async fn apply(&self, ctx: cordis_core::Context, catalog: &Self::Input)
        -> std::result::Result<(), Self::ApplyError> {
        // Attach and reserve before capturing dependencies. Both original
        // generation teardown and kernel pre-stop join this same worker.
        let owner = ContextPreparation::<()>::attach(&ctx).await
            .map_err(std::io::Error::other)?;
        let permit = owner.reserve_start().map_err(std::io::Error::other)?;
        let catalog = Arc::clone(catalog);
        let runtime = tokio::runtime::Handle::current();
        let (ready_tx, ready_rx) = oneshot::channel();
        permit.start(move |cancel| {
            let result = observe_runtime(catalog, runtime, &cancel, ready_tx);
            if let Err(error) = &result {
                tracing::error!(owner = %cancel.owner_id(), %error,
                    "perception preparation owner failed");
            }
            result
        }).map_err(std::io::Error::other)?;
        ready_rx.await.map_err(std::io::Error::other)?
            .map_err(std::io::Error::other)
    }
}

fn prepare_observation(
    registrations: &mut ShippedSourceRegistrations,
    cancel: &PreparationCancellation,
) -> Result<()> {
    let now = Instant::now();
    let catalog = Arc::clone(&registrations.catalog);
    for source in registrations.sources.iter_mut()
        .filter(|source| source.next.is_none_or(|next| now >= next))
    {
        cancel.checkpoint()?;
        // Binding needs only this one unit. A full installed-unit read
        // belongs to an observation itself, which its bound source makes.
        let fact = catalog.node().lock().installed_unit_fact(source.unit_id)?;
        cancel.checkpoint()?;
        source.reconcile(&catalog, fact.as_ref())?;
        if let Some(binding) = source.installed.as_ref().map(|(binding, _)| binding.clone()) {
            cancel.checkpoint()?;
            // Failed acquisition is cached as Unavailable, never replaced by an
            // earlier healthy result. An unprepared exact revision stays Unknown.
            catalog.perception().observe(&binding);
            // An admitted archive can finish after replacement/disable. Retain its
            // old-version history while withdrawing only this owner's old cache.
            let current = catalog.node().lock().installed_unit_fact(source.unit_id)?;
            source.reconcile(&catalog, current.as_ref())?;
        }
        source.next = Some(now + source.refresh);
    }
    Ok(())
}

fn observe_runtime(
    catalog: Arc<CognitionCatalog>,
    runtime: tokio::runtime::Handle,
    cancel: &PreparationCancellation,
    ready: oneshot::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let mut sources = ShippedSourceRegistrations::new(catalog);
    let initial = prepare_observation(&mut sources, cancel);
    let _ = ready.send(initial.as_ref().map(|_| ()).map_err(|error| format!("{error:#}")));
    initial?;
    runtime.block_on(async {
        let mut tick = tokio::time::interval_at(
            tokio::time::Instant::now() + OBSERVATION_REFRESH, OBSERVATION_REFRESH);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! { biased;
                _ = cancel.cancelled() => break,
                _ = tick.tick() => {},
            }
            if cancel.is_cancelled() { break; }
            match prepare_observation(&mut sources, cancel) {
                Ok(()) => {}
                // Node contention delays one refresh; the bound source and
                // its cached observations stay. Any other failure ends the
                // owner as before.
                Err(error) if shenko_node::node_contention(&error) => {
                    tracing::warn!(error = %format!("{error:#}"), "perception preparation met Node contention; retrying next refresh");
                }
                Err(error) => return Err(error),
            }
        }
        Ok::<(), anyhow::Error>(())
    })?;
    // The retained worker drops its exact IDs after its last admitted archive.
    drop(sources);
    Ok(())
}
