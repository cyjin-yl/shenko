// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

//! 纯内存上下文策略。宿主负责度量、持久化、提交前重新核对授权与保留原始经历。
#![forbid(unsafe_code)]

pub mod estimators;
pub mod fold;
pub mod notice;
pub mod policy;
pub mod presets;
pub mod priors;
pub mod rates;
pub mod structure_view;

#[cfg(test)]
mod tests;

pub use estimators::{Compaction, CompactionKind, Pool, SessionEstimators};
pub use fold::{
    FoldReject, FoldValidationInput, ValidatedFold, ValidatedFoldPlan, validate_fold_changes,
};
pub use policy::{
    Decision, DecisionInput, DecisionOutput, Node, NodeKind, PolicyConfig, PolicyController,
};
pub use presets::Preset;
pub use rates::PricingMode;

/// 与 JS Math.round 相同，半整数朝正无穷舍入。
fn round(value: f64) -> f64 {
    (value + 0.5).floor()
}
