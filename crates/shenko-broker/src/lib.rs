pub mod broker;
pub mod admission;
mod execution;
pub mod error_sink;
pub mod ended;
pub mod effort;
pub mod health;
pub mod request;
pub mod provider;
pub mod local_provider;
pub mod anthropic_rules;
pub mod capability;
pub mod model_catalog;
pub mod compat;
pub mod kv;
pub mod native_provider;
pub mod pi_ai_bridge;
pub mod profile;
pub mod registry;
pub mod resource;
pub mod stream;

/// The only response-header family a quota observer may ever read. Kept as
/// one constant so a provider cannot accidentally leak unrelated headers,
/// credentials or gateway extensions into observation evidence.
pub(crate) const QUOTA_HEADER_PREFIX: &str = "anthropic-ratelimit-";

pub use broker::*;
pub use admission::*;
pub use request::*;
pub use provider::*;
pub use local_provider::*;
pub use anthropic_rules::*;
pub use capability::*;
pub use compat::*;
pub use error_sink::*;
pub use effort::*;
pub use health::*;
pub use kv::*;
pub use native_provider::*;
pub use pi_ai_bridge::*;
pub use profile::*;
pub use registry::*;
pub use resource::*;
pub use stream::*;
