//! The QQ channel's capability table against what `describe` can really
//! produce, audited by the shared reachability contract.
//!
//! The table is a promise in both directions, so this case probes the plugin
//! with real targets: every advertised reply kind must describe, every
//! declared capability must be producible, and every denied capability must be
//! refused before a platform action exists.

use std::sync::Arc;

use shenko_types::capability_contract::{
    CapabilityField, CapabilityProbe, audit_capability_reachability,
};
use shenko_types::channel::ChannelPlugin;
use shenko_types::output::PublicationTarget;

use crate::channel::{NapCatChannel, QQ_CHANNEL_ID};
use crate::client::NapCatClient;
use crate::config::NapCatConfig;

fn plugin() -> NapCatChannel {
    let config = NapCatConfig {
        bot_qq: 10000,
        ..Default::default()
    };
    let (client, _events, _actions) =
        NapCatClient::open_isolated(config.clone()).expect("isolated connector opens");
    NapCatChannel::new(config, Arc::new(client))
}

/// One target of this bot's own account, scoped to the conversation it names.
fn target(plugin: &NapCatChannel, kind: &str, id: &str) -> PublicationTarget {
    PublicationTarget::new(QQ_CHANNEL_ID, kind, id.to_string(), plugin.account_scope())
        .with_scope(None, Some(id.to_string()))
}

#[test]
fn the_capability_table_keeps_every_promise_it_makes() {
    let plugin = plugin();
    let probes = vec![
        // The two advertised audiences really describe to a platform action.
        CapabilityProbe::kind("group", target(&plugin, "group", "12345")),
        CapabilityProbe::kind("private", target(&plugin, "private", "10001")),
        // A quote and an image ride on the target and are really produced.
        CapabilityProbe::field(
            CapabilityField::MessageReference,
            target(&plugin, "group", "12345")
                .with_message_reference(Some("998877".to_string())),
        ),
        CapabilityProbe::field(
            CapabilityField::SendImage,
            target(&plugin, "group", "12345")
                .with_image(Some("https://example.com/p.png".to_string())),
        ),
        // `@全体成员` is denied, so the gate refuses it before any action.
        CapabilityProbe::field(
            CapabilityField::MentionAll,
            target(&plugin, "group", "12345").with_mention_all(true),
        ),
        // The three kind-carried capabilities are denied: no such kind exists,
        // so a hidden implementation would show up as a describable target.
        CapabilityProbe::field(CapabilityField::Edit, target(&plugin, "edit", "12345")),
        CapabilityProbe::field(CapabilityField::Retract, target(&plugin, "retract", "12345")),
        CapabilityProbe::field(CapabilityField::Typing, target(&plugin, "typing", "12345")),
    ];
    let violations = audit_capability_reachability(&plugin, &probes);
    assert!(
        violations.is_empty(),
        "the capability table and the plugin's own dispatch disagree: {violations:#?}"
    );
}
