//! Official QQ, WeChat iLink and Feishu/Lark channel adapters.
//!
//! Each adapter is a `shenko_types::channel::ChannelPlugin` that owns one
//! platform's protocol: the authorisation flow, the ingress classification,
//! the actual send/edit/retract/typing/attachment calls and the acceptance
//! verdict. The Shenko core only ever sees the normalized
//! [`shenko_types::channel::ChannelEnvelope`] and the opaque
//! [`shenko_types::output::PublicationTarget`]; the platform's own strings
//! never leak past this boundary.
//!
//! The differences between the platforms are honest facts, not preferences:
//!
//! * the official QQ platform has edit, retract and a channel-only typing
//!   endpoint, and serves groups, single chats and guild channels through
//!   per-application OpenIDs;
//! * the WeChat iLink protocol has no edit, no retract and no typing, serves
//!   a direct conversation only, and stores media on an AES-128-ECB CDN;
//! * Feishu/Lark has edit and retract and a typing endpoint, serves chats
//!   and reply threads, and stores media on its own drive with a typed
//!   message builder.
//!
//! Reception is durable before the platform cursor moves: each monitor writes
//! the classified event into its account's [`ingress::AdapterIngress`] ledger
//! first, and only then advances the provider cursor. The ledger keeps the
//! provider's own frame and stays replayable until the subject's disposition
//! commit acknowledges it, so a crash between reception and admission neither
//! loses the message nor admits it twice.
//!
//! (channel adapter boundary), (platform account model)
//! (channel plugin seam).
//!
//! [`discord_live`] is the opt-in live acceptance harness for the Discord bot
//! transport: environment-only credentials, a real Bot Gateway connection, a
//! received message, a reply and its read-back, the capability table's live
//! basis, bounded rate-limit handling and a credential-free receipt.

pub mod aes;
pub mod common;
pub mod discord_live;
pub mod doctor;
pub mod feishu;
pub mod ilink;
pub mod ingress;
pub mod qq_official;
pub mod runtime;
mod surface;

pub use common::{
    ChannelHealth, HealthState, PlatformAnswer, PlatformHttp, ReplyContext, ReplyContextCache,
    redact_transport_error,
};
pub use doctor::{
    ChannelDoctorReport, DoctorCheck, DoctorOptions, DoctorStatus, diagnose_adapters,
};
pub use ingress::{AdapterIngress, Recorded, SharedAdapterIngress, StoredAdapterEvent};
pub use runtime::{
    AdapterConfigFile, AdapterDeps, AdapterObservation, Adapters, open_ledger, register_adapters,
};
// The capability table is part of the plugin contract, so it is re-exported
// from there rather than owned by this adapter family: the QQ plugin declares
// its own table the same way.
pub use shenko_types::capabilities::ChannelCapabilities;
