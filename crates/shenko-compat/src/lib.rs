//! Shared ledger and installation helpers, not an ecosystem plugin.
//! MCP and Skill are separate crates with independent runtime lifetimes.

pub mod dynamic_mcp;
pub mod installation;
pub mod package;
pub mod artifact;
pub mod recorded;
pub mod runtime;
pub mod usage;

