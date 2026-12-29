//! The Feishu channel's capability table against what `describe` can really
//! produce, audited by the shared reachability contract.
//!
//! The table is a promise in both directions, so this case probes the plugin
//! with real targets: every advertised reply kind must describe, every
//! declared capability must be producible, and every denied capability must be
//! refused before a platform action exists.

use std::sync::Arc;
use std::time::Duration;

use shenko_types::capability_contract::{
    CapabilityField, CapabilityProbe, audit_capability_reachability,
};
use shenko_types::channel::ChannelPlugin;
use shenko_types::output::PublicationTarget;

use crate::common::{HealthState, PlatformHttp, ReplyContextCache};
use crate::feishu::api::FeishuApi;
use crate::feishu::auth::TenantAuth;
use crate::feishu::config::FeishuConfig;
use crate::feishu::events::{
    FEISHU_KIND_CHAT, FEISHU_KIND_EDIT, FEISHU_KIND_RECALL, FEISHU_KIND_THREAD,
};
use crate::feishu::plugin::FeishuChannel;

fn plugin() -> FeishuChannel {
    let config = Arc::new(FeishuConfig::for_app("app", Some("secret".to_string())));
    let http = PlatformHttp::new().expect("the platform client builds");
    let auth = Arc::new(TenantAuth::new(
        Arc::clone(&config),
        PlatformHttp::new().expect("client"),
    ));
    let api = FeishuApi::new(Arc::clone(&config), http, auth);
    FeishuChannel::new(
        config,
        api,
        HealthState::disabled("feishu", "app", "test fixture"),
        ReplyContextCache::new(16, Duration::from_secs(1800)),
    )
}

/// One target of this app's own account, scoped to the chat it names.
fn target(plugin: &FeishuChannel, kind: &str, id: &str) -> PublicationTarget {
    PublicationTarget::new(
        "feishu",
        kind,
        id.to_string(),
        plugin.config().account_scope(),
    )
    .with_scope(None, Some(id.to_string()))
}

#[test]
fn the_capability_table_keeps_every_promise_it_makes() {
    let plugin = plugin();
    // The bot spoke once in this chat, so an edit and a recall have something
    // of its own to address; without that the refusal is honest, not a gap.
    FeishuChannel::remember_own(
        &plugin.own_cache(),
        chrono::Duration::minutes(30),
        "chat-1",
        "om-1",
    );
    let probes = vec![
        // Every advertised audience really describes to a platform action.
        CapabilityProbe::kind(FEISHU_KIND_CHAT, target(&plugin, FEISHU_KIND_CHAT, "chat-1")),
        CapabilityProbe::kind(
            FEISHU_KIND_THREAD,
            target(&plugin, FEISHU_KIND_THREAD, "om-root"),
        ),
        CapabilityProbe::kind(FEISHU_KIND_EDIT, target(&plugin, FEISHU_KIND_EDIT, "chat-1")),
        CapabilityProbe::kind(
            FEISHU_KIND_RECALL,
            target(&plugin, FEISHU_KIND_RECALL, "chat-1"),
        ),
        // The two declared kind-carried capabilities are really produced.
        CapabilityProbe::field(
            CapabilityField::Edit,
            target(&plugin, FEISHU_KIND_EDIT, "chat-1"),
        ),
        CapabilityProbe::field(
            CapabilityField::Retract,
            target(&plugin, FEISHU_KIND_RECALL, "chat-1"),
        ),
        // The typing indicator is denied and no such kind exists, so a hidden
        // implementation would show up as a describable target.
        CapabilityProbe::field(
            CapabilityField::Typing,
            target(&plugin, "feishu-typing", "chat-1"),
        ),
        // The three target-carried capabilities are denied: the gate refuses
        // them before the plugin sees the target.
        CapabilityProbe::field(
            CapabilityField::MessageReference,
            target(&plugin, FEISHU_KIND_CHAT, "chat-1")
                .with_message_reference(Some("om-9".to_string())),
        ),
        CapabilityProbe::field(
            CapabilityField::SendImage,
            target(&plugin, FEISHU_KIND_CHAT, "chat-1")
                .with_image(Some("https://example.com/p.png".to_string())),
        ),
        CapabilityProbe::field(
            CapabilityField::MentionAll,
            target(&plugin, FEISHU_KIND_CHAT, "chat-1").with_mention_all(true),
        ),
    ];
    let violations = audit_capability_reachability(&plugin, &probes);
    assert!(
        violations.is_empty(),
        "the capability table and the plugin's own dispatch disagree: {violations:#?}"
    );
}
