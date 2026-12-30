//! The WeChat iLink channel's capability table against what `describe` can
//! really produce, audited by the shared reachability contract.
//!
//! The table is a promise in both directions, so this case probes the plugin
//! with real targets: the one advertised reply kind must describe, and every
//! denied capability must be refused before a platform action exists.

use std::sync::Arc;
use std::time::Duration;

use shenko_types::capability_contract::{
    CapabilityField, CapabilityProbe, audit_capability_reachability,
};
use shenko_types::channel::ChannelPlugin;
use shenko_types::output::PublicationTarget;

use crate::common::{HealthState, PlatformHttp, ReplyContext, ReplyContextCache};
use crate::ilink::api::ILinkApi;
use crate::ilink::config::ILinkConfig;
use crate::ilink::events::{ILINK_CHANNEL_ID, ILINK_KIND_DIRECT};
use crate::ilink::plugin::ILinkChannel;

fn plugin() -> ILinkChannel {
    let config = Arc::new(ILinkConfig::new("bot-token", "bot-1"));
    let api = ILinkApi::new(
        Arc::clone(&config),
        PlatformHttp::new().expect("the platform client builds"),
    );
    ILinkChannel::new(
        config,
        api,
        HealthState::disabled("ilink", "bot-1", "test fixture"),
        ReplyContextCache::new(16, Duration::from_secs(1800)),
    )
}

/// One target of this bot's own account, scoped to the conversation it names.
fn target(plugin: &ILinkChannel, kind: &str, id: &str) -> PublicationTarget {
    PublicationTarget::new(
        ILINK_CHANNEL_ID,
        kind,
        id.to_string(),
        plugin.account_scope(),
    )
    .with_scope(None, Some(id.to_string()))
}

#[test]
fn the_capability_table_keeps_every_promise_it_makes() {
    let plugin = plugin();
    // The connector remembers the conversation's own context token from the
    // inbound message, so the one advertised audience can be described.
    plugin.replies().record(
        "wxid_user",
        ReplyContext {
            message_id: "m-1".to_string(),
            context_token: Some("ctx-1".to_string()),
            thread_id: None,
            at: chrono::Utc::now(),
        },
    );
    let probes = vec![
        CapabilityProbe::kind(
            ILINK_KIND_DIRECT,
            target(&plugin, ILINK_KIND_DIRECT, "wxid_user"),
        ),
        // The protocol has no edit, retract or typing endpoint, and no such
        // kind exists: a hidden implementation would show up as describable.
        CapabilityProbe::field(
            CapabilityField::Edit,
            target(&plugin, "ilink-edit", "wxid_user"),
        ),
        CapabilityProbe::field(
            CapabilityField::Retract,
            target(&plugin, "ilink-retract", "wxid_user"),
        ),
        CapabilityProbe::field(
            CapabilityField::Typing,
            target(&plugin, "ilink-typing", "wxid_user"),
        ),
        // The three target-carried capabilities are denied: the gate refuses
        // them before the plugin sees the target.
        CapabilityProbe::field(
            CapabilityField::MessageReference,
            target(&plugin, ILINK_KIND_DIRECT, "wxid_user")
                .with_message_reference(Some("m-1".to_string())),
        ),
        CapabilityProbe::field(
            CapabilityField::SendImage,
            target(&plugin, ILINK_KIND_DIRECT, "wxid_user")
                .with_image(Some("https://example.com/p.png".to_string())),
        ),
        CapabilityProbe::field(
            CapabilityField::MentionAll,
            target(&plugin, ILINK_KIND_DIRECT, "wxid_user").with_mention_all(true),
        ),
    ];
    let violations = audit_capability_reachability(&plugin, &probes);
    assert!(
        violations.is_empty(),
        "the capability table and the plugin's own dispatch disagree: {violations:#?}"
    );
}
