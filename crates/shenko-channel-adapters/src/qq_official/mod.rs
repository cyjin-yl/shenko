//! The official QQ bot channel adapter.
//!
//! The platform speaks a WebSocket gateway (`v2/events`) with `OPCODE 13`
//! intents and an HTTPS OpenAPI v2. Every identity is a per-application
//! OpenID; the numeric QQ number is not available to an official bot and
//! this adapter never pretends otherwise.

pub mod api;
pub mod config;
pub mod events;
pub mod gateway;
pub mod group_names;
pub mod operations;
pub mod outbound;
mod rich;
pub mod plugin;

pub use config::QqOfficialConfig;
pub use group_names::GroupNameCache;
pub use outbound::{
    OfficialOutbound, OutboundScope, build_outbound, build_outbound_with_options,
    caption_with_options,
};
pub use plugin::QqOfficialChannel;
