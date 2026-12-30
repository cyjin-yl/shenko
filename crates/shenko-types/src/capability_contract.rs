//! The reachability contract of a declared capability table.
//!
//! A capability table is a promise in both directions: a `true` field says
//! `describe` can really produce the action (including the concrete dispatch
//! payload for capabilities that ride on `Send`), and a `false` field says the
//! plugin refuses it before the platform ever sees a request. A table that
//! promises an action the plugin cannot produce is a phantom capability: the
//! model is told it may do something that can never be armed.
//!
//! This module turns that promise into a mechanical audit. A plugin is
//! probed with real targets, and the outcome is compared with what the table
//! declares — an advertised reply kind that cannot be described, a probe whose
//! reply-kind label disagrees with its target, a declared capability that is
//! refused or silently dropped into a plain send, and a denied capability that
//! is still describable are all violations.
//!
//! The audit lives in the types crate on purpose: every channel family runs
//! the same contract, so "what the table says" and "what the plugin can
//! produce" cannot drift apart per adapter.

use std::fmt;
use std::sync::Arc;

use crate::capabilities::ChannelCapabilities;
use crate::channel::{ChannelAction, ChannelDispatch, ChannelPlugin, capability_gate};
use crate::output::PublicationTarget;

/// Adapter-supplied check proving that a `ChannelDispatch` actually carries a
/// declared capability (for example, a OneBot `reply` segment with the original
/// message ID, an image attachment with its source, or an `@全体成员` marker).
pub type DispatchCheck = Arc<dyn Fn(&ChannelDispatch) -> Result<(), String> + Send + Sync>;

/// One capability of the table that a probe can exercise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CapabilityField {
    /// Editing a delivered message.
    Edit,
    /// Retracting a delivered message.
    Retract,
    /// Publishing a typing indicator.
    Typing,
    /// Addressing the original message of the same conversation.
    MessageReference,
    /// Sending one image with the message.
    SendImage,
    /// Triggering `@全体成员` in a group or channel.
    MentionAll,
}

impl CapabilityField {
    /// Every capability a probe has to cover.
    pub const ALL: [CapabilityField; 6] = [
        CapabilityField::Edit,
        CapabilityField::Retract,
        CapabilityField::Typing,
        CapabilityField::MessageReference,
        CapabilityField::SendImage,
        CapabilityField::MentionAll,
    ];

    /// The field's name in the capability table.
    pub fn name(self) -> &'static str {
        match self {
            CapabilityField::Edit => "edit",
            CapabilityField::Retract => "retract",
            CapabilityField::Typing => "typing",
            CapabilityField::MessageReference => "message_reference",
            CapabilityField::SendImage => "send_image",
            CapabilityField::MentionAll => "mention_all",
        }
    }

    /// What the table declares for this capability.
    pub fn declared(self, table: &ChannelCapabilities) -> bool {
        match self {
            CapabilityField::Edit => table.edit,
            CapabilityField::Retract => table.retract,
            CapabilityField::Typing => table.typing,
            CapabilityField::MessageReference => table.message_reference,
            CapabilityField::SendImage => table.send_image,
            CapabilityField::MentionAll => table.mention_all,
        }
    }

    /// The action a described target must carry when the capability is
    /// declared. The three capabilities that ride on a target field travel
    /// with an ordinary send, so they have no action of their own and must
    /// instead verify the concrete `Send` dispatch payload.
    pub fn required_action(self) -> Option<ChannelAction> {
        match self {
            CapabilityField::Edit => Some(ChannelAction::Edit),
            CapabilityField::Retract => Some(ChannelAction::Retract),
            CapabilityField::Typing => Some(ChannelAction::Typing),
            CapabilityField::MessageReference
            | CapabilityField::SendImage
            | CapabilityField::MentionAll => None,
        }
    }

    /// Whether the capability is carried by a reply kind instead of by a
    /// field of the target itself.
    pub fn is_kind_carried(self) -> bool {
        matches!(
            self,
            CapabilityField::Edit | CapabilityField::Retract | CapabilityField::Typing
        )
    }

    /// Whether this target really carries what the capability needs. A probe
    /// that does not is no evidence either way.
    fn exercised_by(self, target: &PublicationTarget) -> bool {
        match self {
            CapabilityField::MessageReference => target.reply_to_message_id.is_some(),
            CapabilityField::SendImage => target.image.is_some(),
            CapabilityField::MentionAll => target.mention_all,
            CapabilityField::Edit | CapabilityField::Retract | CapabilityField::Typing => true,
        }
    }
}

/// What one probe asks the plugin for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeSubject {
    /// One reply kind the plugin advertises.
    Kind(String),
    /// One capability of the table.
    Field(CapabilityField),
}

/// One probe: a sealed target, its content, what the probe is about, and an
/// optional dispatch payload verifier (mandatory when auditing a declared
/// capability that rides on `ChannelAction::Send`).
#[derive(Clone)]
pub struct CapabilityProbe {
    /// What the probe exercises.
    pub subject: ProbeSubject,
    /// The target the plugin is asked to describe.
    pub target: PublicationTarget,
    /// The content the plugin is asked to describe.
    pub content: String,
    /// Optional verifier for the described `ChannelDispatch`.
    pub verify_dispatch: Option<DispatchCheck>,
}

impl fmt::Debug for CapabilityProbe {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CapabilityProbe")
            .field("subject", &self.subject)
            .field("target", &self.target)
            .field("content", &self.content)
            .field("verify_dispatch", &self.verify_dispatch.is_some())
            .finish()
    }
}

impl CapabilityProbe {
    /// A probe for one advertised reply kind. `kind` must match `target.kind`.
    pub fn kind(kind: impl Into<String>, target: PublicationTarget) -> Self {
        Self {
            subject: ProbeSubject::Kind(kind.into()),
            target,
            content: String::new(),
            verify_dispatch: None,
        }
    }

    /// A probe for one capability of the table.
    pub fn field(field: CapabilityField, target: PublicationTarget) -> Self {
        Self {
            subject: ProbeSubject::Field(field),
            target,
            content: String::new(),
            verify_dispatch: None,
        }
    }

    /// Give the probe a body to describe.
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
        self
    }

    /// Attach a dispatch payload assertion executed when `describe` succeeds
    /// for a declared capability (or advertised reply kind).
    pub fn with_dispatch_check<F>(mut self, check: F) -> Self
    where
        F: Fn(&ChannelDispatch) -> Result<(), String> + Send + Sync + 'static,
    {
        self.verify_dispatch = Some(Arc::new(check));
        self
    }
}

/// The capability a described action belongs to, when it has one of its own.
fn field_of_action(action: ChannelAction) -> Option<CapabilityField> {
    match action {
        ChannelAction::Edit => Some(CapabilityField::Edit),
        ChannelAction::Retract => Some(CapabilityField::Retract),
        ChannelAction::Typing => Some(CapabilityField::Typing),
        ChannelAction::Send | ChannelAction::Admin => None,
    }
}

/// Audit one plugin against its own capability table.
///
/// An empty result is a table that keeps its promises. Every entry names one
/// violation: an advertised reply kind nobody can describe (or whose probe
/// target disagrees with its label), a declared capability the plugin refuses
/// or silently drops into a plain send, a denied capability the plugin still
/// produces, or a structural contradiction between the table and the plugin's
/// own reply kinds and management operations.
pub fn audit_capability_reachability(
    plugin: &dyn ChannelPlugin,
    probes: &[CapabilityProbe],
) -> Vec<String> {
    let table = plugin.capabilities();
    let channel = plugin.channel_id().to_string();
    let mut violations = Vec::new();

    // The table and the plugin's own surface must not contradict each other.
    if table.administration != !plugin.operations().is_empty() {
        violations.push(format!(
            "{channel}: administration is declared {} while the plugin offers {} management operations",
            table.administration,
            plugin.operations().len()
        ));
    }
    let audience = table.direct || table.group || table.thread || table.guild_channel;
    if audience != !plugin.kinds().is_empty() {
        violations.push(format!(
            "{channel}: an audience is declared ({audience}) while the plugin advertises {} reply kinds",
            plugin.kinds().len()
        ));
    }

    // Nothing is proven about a capability nobody probed. A kind probe only
    // counts toward coverage when its target actually carries that kind.
    for kind in plugin.kinds() {
        if !probes.iter().any(|probe| {
            matches!(&probe.subject, ProbeSubject::Kind(tag) if *tag == kind.tag && probe.target.kind == *tag)
        }) {
            violations.push(format!(
                "{channel}: advertised reply kind {} has no matching reachability probe",
                kind.tag
            ));
        }
    }
    for field in CapabilityField::ALL {
        if !probes
            .iter()
            .any(|probe| probe.subject == ProbeSubject::Field(field))
        {
            violations.push(format!(
                "{channel}: capability {} has no reachability probe",
                field.name()
            ));
        }
    }

    for probe in probes {
        match &probe.subject {
            ProbeSubject::Kind(kind) => {
                if !plugin.kinds().iter().any(|advertised| advertised.tag == *kind) {
                    violations.push(format!(
                        "{channel}: a probe names reply kind {kind}, which the plugin does not advertise"
                    ));
                    continue;
                }
                if probe.target.kind != *kind {
                    violations.push(format!(
                        "{channel}: reply kind probe {kind} does not match target kind {}",
                        probe.target.kind
                    ));
                    continue;
                }
                let described = capability_gate(&table, &probe.target)
                    .and_then(|()| plugin.describe(&probe.target, &probe.content));
                match described {
                    Err(error) => violations.push(format!(
                        "{channel}: advertised reply kind {kind} cannot be described: {error:?}"
                    )),
                    Ok(dispatch) => {
                        if let Some(field) = field_of_action(dispatch.action)
                            && !field.declared(&table)
                        {
                            violations.push(format!(
                                "{channel}: reply kind {kind} produces a {:?} action while the table declares {} false",
                                dispatch.action,
                                field.name()
                            ));
                        }
                        if let Some(check) = &probe.verify_dispatch
                            && let Err(detail) = check(&dispatch)
                        {
                            violations.push(format!(
                                "{channel}: reply kind {kind} failed dispatch verification: {detail}"
                            ));
                        }
                    }
                }
            }
            ProbeSubject::Field(field) => {
                let declared = field.declared(&table);
                if declared && !field.exercised_by(&probe.target) {
                    violations.push(format!(
                        "{channel}: the probe for the declared capability {} does not carry what it needs, so it proves nothing",
                        field.name()
                    ));
                }
                if !declared {
                    // A probe that cannot fail is no evidence of a refusal.
                    let detectable = if field.is_kind_carried() {
                        !plugin
                            .kinds()
                            .iter()
                            .any(|kind| kind.tag == probe.target.kind)
                    } else {
                        field.exercised_by(&probe.target)
                    };
                    if !detectable {
                        violations.push(format!(
                            "{channel}: the probe for the denied capability {} could not detect a hidden one",
                            field.name()
                        ));
                    }
                }
                let described = capability_gate(&table, &probe.target)
                    .and_then(|()| plugin.describe(&probe.target, &probe.content));
                match (declared, described) {
                    (true, Ok(dispatch)) => {
                        if let Some(action) = field.required_action() {
                            if dispatch.action != action {
                                violations.push(format!(
                                    "{channel}: {} is declared, but the probe produced {:?} instead of {action:?}",
                                    field.name(),
                                    dispatch.action
                                ));
                            } else if let Some(check) = &probe.verify_dispatch
                                && let Err(detail) = check(&dispatch)
                            {
                                violations.push(format!(
                                    "{channel}: {} is declared, but the described dispatch failed verification: {detail}",
                                    field.name()
                                ));
                            }
                        } else if dispatch.action != ChannelAction::Send {
                            violations.push(format!(
                                "{channel}: {} is declared, but the probe produced {:?} instead of Send",
                                field.name(),
                                dispatch.action
                            ));
                        } else if let Some(check) = &probe.verify_dispatch {
                            if let Err(detail) = check(&dispatch) {
                                violations.push(format!(
                                    "{channel}: {} is declared, but the described Send payload did not carry it: {detail}",
                                    field.name()
                                ));
                            }
                        } else {
                            violations.push(format!(
                                "{channel}: declared capability {} rides on Send and must attach a dispatch payload check",
                                field.name()
                            ));
                        }
                    }
                    (true, Err(error)) => violations.push(format!(
                        "{channel}: {} is declared, but the plugin refuses it: {error:?}",
                        field.name()
                    )),
                    (false, Ok(dispatch)) => violations.push(format!(
                        "{channel}: {} is declared false, but the plugin still describes {:?} for it",
                        field.name(),
                        dispatch.action
                    )),
                    (false, Err(_)) => {}
                }
            }
        }
    }

    violations
}
