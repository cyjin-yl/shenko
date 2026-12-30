//! The QQ channel's capability table against what `describe` can really
//! produce, audited by the shared reachability contract.
//!
//! The table is a promise in both directions, so this case probes the plugin
//! with real targets: every advertised reply kind must describe, every
//! declared capability must be producible (including concrete `Send` payload
//! evidence for quotes and images), and every denied capability must be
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

fn canonical_probes(plugin: &NapCatChannel) -> Vec<CapabilityProbe> {
    vec![
        // The two advertised audiences really describe to a platform action.
        CapabilityProbe::kind("group", target(plugin, "group", "12345")),
        CapabilityProbe::kind("private", target(plugin, "private", "10001")),
        // A quote rides on Send and must emit a OneBot `reply` segment carrying the original ID.
        CapabilityProbe::field(
            CapabilityField::MessageReference,
            target(plugin, "group", "12345")
                .with_message_reference(Some("998877".to_string())),
        )
        .with_content("following up")
        .with_dispatch_check(|dispatch| {
            let has_reply = dispatch
                .params
                .get("message")
                .and_then(|value| value.as_array())
                .is_some_and(|segments| {
                    segments.iter().any(|segment| {
                        segment.get("type").and_then(|v| v.as_str()) == Some("reply")
                            && segment
                                .get("data")
                                .and_then(|d| d.get("id"))
                                .and_then(|v| v.as_str())
                                == Some("998877")
                    })
                });
            if has_reply {
                Ok(())
            } else {
                Err(format!(
                    "expected OneBot reply segment with id=998877 in params.message, got {}",
                    dispatch.params
                ))
            }
        }),
        // An image rides on Send and must produce a concrete image attachment with its source URL.
        CapabilityProbe::field(
            CapabilityField::SendImage,
            target(plugin, "group", "12345")
                .with_image(Some("https://example.com/p.png".to_string())),
        )
        .with_dispatch_check(|dispatch| {
            let has_image = dispatch.attachments.iter().any(|attachment| {
                attachment.kind == "image"
                    && attachment.locator.url.as_deref() == Some("https://example.com/p.png")
            });
            if has_image {
                Ok(())
            } else {
                Err(format!(
                    "expected image attachment with url https://example.com/p.png, got {:?}",
                    dispatch.attachments
                ))
            }
        }),
        // `@全体成员` is denied, so the gate refuses it before any action.
        CapabilityProbe::field(
            CapabilityField::MentionAll,
            target(plugin, "group", "12345").with_mention_all(true),
        ),
        // The three kind-carried capabilities are denied: no such kind exists,
        // so a hidden implementation would show up as a describable target.
        CapabilityProbe::field(CapabilityField::Edit, target(plugin, "edit", "12345")),
        CapabilityProbe::field(CapabilityField::Retract, target(plugin, "retract", "12345")),
        CapabilityProbe::field(CapabilityField::Typing, target(plugin, "typing", "12345")),
    ]
}

#[test]
fn the_capability_table_keeps_every_promise_it_makes() {
    let plugin = plugin();
    let probes = canonical_probes(&plugin);
    let violations = audit_capability_reachability(&plugin, &probes);
    assert!(
        violations.is_empty(),
        "the capability table and the plugin's own dispatch disagree: {violations:#?}"
    );
}

#[test]
fn mismatched_reply_kind_probe_fails_the_audit() {
    let plugin = plugin();
    let mut probes = canonical_probes(&plugin);
    // Label claims `private`, but the target actually describes `group`.
    probes[1] = CapabilityProbe::kind("private", target(&plugin, "group", "12345"));
    let violations = audit_capability_reachability(&plugin, &probes);
    assert!(
        violations.iter().any(|v| v.contains("does not match target kind")),
        "expected kind/target mismatch violation, got {violations:#?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("advertised reply kind private has no matching reachability probe")),
        "expected missing private coverage violation, got {violations:#?}"
    );
}

struct DroppingSendFeatures {
    inner: NapCatChannel,
}

impl shenko_types::channel::ChannelPlugin for DroppingSendFeatures {
    fn channel_id(&self) -> &str { self.inner.channel_id() }
    fn account_scope(&self) -> String { self.inner.account_scope() }
    fn capabilities(&self) -> shenko_types::capabilities::ChannelCapabilities {
        self.inner.capabilities()
    }
    fn operations(&self) -> &[shenko_types::channel::ChannelOperation] {
        self.inner.operations()
    }
    fn sources(&self) -> &[String] { self.inner.sources() }
    fn kinds(&self) -> &[shenko_types::channel::ReplyKind] { self.inner.kinds() }
    fn prompt_names(&self) -> &str { self.inner.prompt_names() }
    fn classify(&self, source: &str, raw: &serde_json::Value) -> Option<shenko_types::channel::ChannelEnvelope> {
        self.inner.classify(source, raw)
    }
    fn staged_text(&self, envelope: &shenko_types::channel::ChannelEnvelope) -> String {
        self.inner.staged_text(envelope)
    }
    fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget> {
        self.inner.resolve_reply(kind, id)
    }
    fn resolve_reply_checked(&self, kind: &str, id: &str) -> Result<PublicationTarget, String> {
        self.inner.resolve_reply_checked(kind, id)
    }
    fn resolve_operation(
        &self,
        operation: &shenko_types::channel::ChannelOperation,
        params: &serde_json::Value,
    ) -> Option<PublicationTarget> {
        self.inner.resolve_operation(operation, params)
    }
    fn describe(
        &self,
        target: &PublicationTarget,
        content: &str,
    ) -> Result<shenko_types::channel::ChannelDispatch, shenko_types::channel::ChannelError> {
        let mut plain = target.clone();
        plain.reply_to_message_id = None;
        plain.image = None;
        self.inner.describe(&plain, content)
    }
    fn dispatch(
        &self,
        dispatch: &shenko_types::channel::ChannelDispatch,
        content: &str,
    ) -> shenko_types::channel::BoxFuture<'static, Result<shenko_types::channel::ChannelReceipt, shenko_types::channel::ChannelError>> {
        self.inner.dispatch(dispatch, content)
    }
}

#[test]
fn declared_send_capabilities_dropped_into_plain_send_fail_the_audit() {
    let inner = plugin();
    let probes = canonical_probes(&inner);
    let broken = DroppingSendFeatures { inner };
    let violations = audit_capability_reachability(&broken, &probes);
    assert!(
        violations.iter().any(|v| v.contains("message_reference is declared")),
        "expected message_reference payload violation, got {violations:#?}"
    );
    assert!(
        violations.iter().any(|v| v.contains("send_image is declared")),
        "expected send_image payload violation, got {violations:#?}"
    );
}
