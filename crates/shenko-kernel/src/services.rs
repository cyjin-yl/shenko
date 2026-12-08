//! The runtime's own services.
//!
//! The assembly root owns three live registries: the hook graph, the plugin
//! runtime registry, and the root egress policy. All of them are published on
//! the runtime's root context as ordinary Cordis services, so a plugin resolves
//! them through the native service lookup instead of keeping its own copy or
//! reaching for a global.
//!
//! They are published together by one plugin: a plugin that can see the hook
//! graph can also see what the runtime currently offers and which egress its
//! own implementation declared, and all three disappear together when the root
//! is torn down.
use std::convert::Infallible;
use std::sync::Arc;

use cordis_core::{Context, Plugin, Service};
use shenko_types::cognition::CognitionProjection;

use crate::hooks::HookRegistry;
use crate::policy::PluginPolicyRegistry;
use crate::runtime::PluginRuntime;

/// The service name of the hook graph.
pub const HOOK_REGISTRY_SERVICE: &str = "shenko.hooks/v1";

/// The service name of the plugin-provided cognition read model.
pub const COGNITION_PROJECTION_SERVICE: &str = "shenko.cognition.projection/v1";

/// Type-erased only at the plugin boundary; the subject still consumes the
/// typed [`CognitionProjection`] contract from `shenko-types`.
pub struct CognitionProjectionHandle(pub Arc<dyn CognitionProjection>);

impl Service for CognitionProjectionHandle {
    const NAME: &'static str = COGNITION_PROJECTION_SERVICE;
}

impl Service for HookRegistry {
    const NAME: &'static str = HOOK_REGISTRY_SERVICE;
}

/// Publishes the hook graph, the live plugin runtime registry and the root
/// egress policy.
pub struct RuntimeServicesPlugin;

impl Plugin for RuntimeServicesPlugin {
    type Config = (
        Arc<PluginRuntime>,
        Arc<HookRegistry>,
        Arc<PluginPolicyRegistry>,
    );
    type Input = (
        Arc<PluginRuntime>,
        Arc<HookRegistry>,
        Arc<PluginPolicyRegistry>,
    );
    type PrepareError = Infallible;
    type ApplyError = cordis_core::service::ServicePublishError;

    fn name(&self) -> std::borrow::Cow<'_, str> {
        std::borrow::Cow::Borrowed("shenko-runtime-services")
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, services: &Self::Input) -> Result<(), Self::ApplyError> {
        let _runtime = ctx.provide(services.0.clone())?;
        let _hooks = ctx.provide(services.1.clone())?;
        let _policy = ctx.provide(services.2.clone())?;
        // The registry and the graph are published together, so they are
        // bound together: a capability that appears or disappears produces a
        // `runtime.capability_changed` event in the graph.
        services.0.attach_hook_graph(services.1.clone());
        Ok(())
    }
}
