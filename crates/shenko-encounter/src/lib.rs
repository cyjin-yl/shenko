//! Encounters between Shenko subjects (decision 0008 §4).
//!
//! An encounter is proven by the other subject's public key, never by its
//! name. This crate owns the pieces every encounter transport shares:
//!
//! - [`SubjectKey`]: the subject's Ed25519 signing key, persisted owner-only;
//! - [`Card`] / [`SignedCard`]: the bounded public card a subject offers, with
//!   only what it chooses to publish (no credentials, memory or owner data);
//! - [`lan`]: the first transport, a signed LAN multicast beacon;
//! - [`presence`]: which verified sightings are new encounter episodes;
//! - [`channel`]: the receive-only `encounter` channel plugin, which maps a
//!   verified encounter into the channel boundary so it reaches the subject
//!   and the owner's IM like any other inbound message;
//! - [`listener`]: the resident Cordis plugin that listens on the LAN.
//!
//! Durable recording stays with the sink the assembly injects
//! ([`EncounterSink`]); this crate never touches the Store.

pub mod card;
pub mod channel;
pub mod key;
pub mod lan;
pub mod listener;
pub mod presence;
#[cfg(test)]
mod test_support;

pub use card::{Card, CardError, MAX_AGE_SECS, MAX_DATAGRAM_BYTES, SignedCard, VerifiedCard};
pub use channel::{EncounterChannel, LanListening};
pub use key::{KeyError, PublicIdentity, SubjectKey};
pub use lan::{Encounter, LAN_GROUP, LAN_PORT, LAN_TRANSPORT, LanBeacon};
pub use listener::{EncounterSink, LanListener, LanListenerConfig, ListenerHealth};
pub use presence::{Presence, PresenceBounds, Sighting};
