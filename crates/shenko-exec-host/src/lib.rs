pub mod executor;
pub mod build_provider;
pub use executor::*;
pub use build_provider::*;

pub mod native_task;
pub use native_task::*;
mod recorded;
#[cfg(test)]
mod test_fixture;
pub mod plugin_learning;
pub use plugin_learning::*;
pub mod capability_growth;
pub use capability_growth::*;

pub mod workspace_tools;
pub mod version_service;
pub use version_service::*;

pub mod computer_use;
pub use computer_use::*;

pub mod browser;
pub use browser::*;

mod history_inspect_task;
pub mod history_task;
pub use history_task::*;

pub mod obelisk_runtime;
pub use obelisk_runtime::*;
pub mod external_history;

pub mod net_probe;
pub use net_probe::*;

pub mod document_task;
pub use document_task::{DocumentParseHandler, DOCUMENT_OXR_UNIT};

pub mod net_fixture;
pub use net_fixture::*;

pub mod memory_task;
pub use memory_task::*;

pub mod message_filter_task;
pub use message_filter_task::*;

pub mod runtime_error;
pub use runtime_error::*;

pub mod self_knowledge_task;
pub use self_knowledge_task::*;

pub mod cognition_task;
pub use cognition_task::*;

pub mod cognition_judge;
pub use cognition_judge::*;

pub mod cognition_query;
pub use cognition_query::*;

pub mod cognition_rollback;
pub use cognition_rollback::*;

pub mod cognition_trial;
pub use cognition_trial::*;

mod runtime_perception;
pub use runtime_perception::RuntimePerceptionPlugin;

pub mod clock_contribution;
pub mod conversation_anchor;
mod contribution_refresh;
pub mod inflight_tasks_contribution;
pub mod own_interests_contribution;
pub mod publication_hygiene_contribution;
pub mod runtime_environment_contribution;

pub mod awareness_host;
pub use awareness_host::*;

pub mod wasi_task;
pub use wasi_task::*;

mod bash_inbox;
pub mod bash_task;
pub use bash_task::*;

pub mod svg_render;
pub use svg_render::*;

pub mod contact_task;
pub use contact_task::*;

pub mod research_task;
pub use research_task::*;

pub mod retention_task;
pub use retention_task::*;

pub mod builtin;
pub use builtin::*;
pub mod person_task;
pub use person_task::*;

pub mod life_identity;
pub use life_identity::*;
pub mod node_capabilities_task;
pub use node_capabilities_task::*;

pub mod node_selection_task;
pub use node_selection_task::*;

pub mod ssh_task;
pub use ssh_task::*;
pub mod desktop;
pub use desktop::*;

#[cfg(target_os = "windows")]
pub mod desktop_windows;
#[cfg(target_os = "windows")]
pub use desktop_windows::*;

#[cfg(target_os = "macos")]
pub mod desktop_macos;
#[cfg(target_os = "macos")]
pub use desktop_macos::*;

#[cfg(target_os = "linux")]
pub mod takeover_proof;

#[cfg(test)]
mod effect_contract_tests;
