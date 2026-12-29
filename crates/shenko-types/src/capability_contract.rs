//! The reachability contract of a declared capability table.
//!
//! A capability table is a promise in both directions: a `true` field says
//! `describe` can really produce the action, and a `false` field says the
//! plugin refuses it before the platform ever sees a request. A table that
//! promises an action the plugin cannot produce is a phantom capability: the
//! model is told it may do something that can never be armed.
//!
//! This module turns that promise into a mechanical audit. A plugin is
//! probed with real targets, and the outcome is compared with what the table
//! declares — an advertised reply kind that cannot be described, a declared
//! capability that is refused, and a denied capability that is still
//! describable are all violations.
//!
//! The audit lives in the types crate on purpose: every channel family runs
//! the same contract, so "what the table says" and "what the plugin can
//! produce" cannot drift apart per adapter.

use crate::capabilities::ChannelCapabilities;
use crate::channel::{ChannelAction, ChannelPlugin, capability_gate};
use crate::output::PublicationTarget;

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
    /// with an ordinary send, so they have no action of their own.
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

/// One probe: a sealed target, its content, and what the probe is about.
#[derive(Debug, Clone)]
pub struct CapabilityProbe {
    /// What the probe exercises.
    pub subject: ProbeSubject,
    /// The target the plugin is asked to describe.
    pub target: PublicationTarget,
    /// The content the plugin is asked to describe.
    pub content: String,
}

impl CapabilityProbe {
    /// A probe for one advertised reply kind.
    pub fn kind(kind: impl Into<String>, target: PublicationTarget) -> Self {
        Self {
            subject: ProbeSubject::Kind(kind.into()),
            target,
            content: String::new(),
        }
    }

    /// A probe for one capability of the table.
    pub fn field(field: CapabilityField, target: PublicationTarget) -> Self {
        Self {
            subject: ProbeSubject::Field(field),
            target,
            content: String::new(),
        }
    }

    /// Give the probe a body to describe.
    pub fn with_content(mut self, content: impl Into<String>) -> Self {
        self.content = content.into();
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
/// violation: an advertised reply kind nobody can describe, a declared
/// capability the plugin refuses, a denied capability the plugin still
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

    // Nothing is proven about a capability nobody probed.
    for kind in plugin.kinds() {
        if !probes
            .iter()
            .any(|probe| matches!(&probe.subject, ProbeSubject::Kind(tag) if *tag == kind.tag))
        {
            violations.push(format!(
                "{channel}: advertised reply kind {} has no reachability probe",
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
        let described = capability_gate(&table, &probe.target)
            .and_then(|()| plugin.describe(&probe.target, &probe.content));
        match &probe.subject {
            ProbeSubject::Kind(kind) => {
                if !plugin.kinds().iter().any(|advertised| advertised.tag == *kind) {
                    violations.push(format!(
                        "{channel}: a probe names reply kind {kind}, which the plugin does not advertise"
                    ));
                    continue;
                }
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
                match (declared, described) {
                    (true, Ok(dispatch)) => {
                        if let Some(action) = field.required_action()
                            && dispatch.action != action
                        {
                            violations.push(format!(
                                "{channel}: {} is declared, but the probe produced {:?} instead of {action:?}",
                                field.name(),
                                dispatch.action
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
