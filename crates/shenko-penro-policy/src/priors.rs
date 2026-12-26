// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

//! 上游 POLICY_PRIORS。估算和成本计算保留双精度，只有上游指定的步骤取整。
pub const INIT_REUSE_TAU: f64 = 10.;
pub const TAU_MIN: f64 = 4.;
pub const TAU_MAX: f64 = 40.;
pub const TAU_MAX_STEP_DELTA: f64 = 8.;
pub const EWMA_TAU_ALPHA: f64 = 0.25;
pub const ARCHIVE_FEEDBACK_DECAY: f64 = 0.9;
pub const ARCHIVE_MISS_BOOST: f64 = 1.35;
pub const INIT_STEP_DELTAS: [f64; 4] = [480., 915., 1584., 2024.];
pub const DELTA_WINDOW_LEN: usize = 20;
pub const INIT_OFFLOAD_ALPHA: f64 = 1.;
pub const INIT_OFFLOAD_BETA: f64 = 9.;
pub const OFFLOAD_MAX_EFFECTIVE_N: f64 = 20.;
pub const DEFAULT_PREVIEW_TOKENS: f64 = 650.;
pub const PREVIEW_METADATA_FLOOR_TOKENS: f64 = 90.;
pub const DEFAULT_RELOAD_SLICE_TOKENS: f64 = 1000.;
pub const MIN_PAYBACK_CALLS: f64 = 20.;
pub const PAYBACK_TAU_MULT: f64 = 3.;
pub const ERROR_INGRESS_FLOOR_TOKENS: f64 = 8000.;
pub const OFFLOAD_Q_MAX: f64 = 0.85;
pub const MAX_CARRY_STEPS: f64 = 128.;
pub const INIT_COMPACT_OUT: f64 = 1000.;
pub const COMPACT_OUT_MIN: f64 = 300.;
pub const COMPACT_OUT_MAX: f64 = 4500.;
pub const INIT_SUMMARY_RATIO: f64 = 0.08;
pub const SUMMARY_RATIO_MIN: f64 = 0.03;
pub const SUMMARY_RATIO_MAX: f64 = 0.35;
pub const INIT_FOLD_RATIO: f64 = 0.4;
pub const FOLD_RATIO_MIN: f64 = 0.15;
pub const FOLD_RATIO_MAX: f64 = 0.7;
pub const EWMA_RATIO_ALPHA: f64 = 0.3;
pub const ACTIVE_SKI_RENTAL_MULT: f64 = crate::presets::DEFAULT_ACTIVE_WORK_HYSTERESIS;
pub const DEFAULT_CLIFF_MULT: f64 = 2.;
pub const ROUNDTRIP_IN_TOKENS: f64 = 400.;
pub const ROUNDTRIP_OUT_TOKENS: f64 = 350.;
pub const SUFFIX_TEXT_TOKENS: f64 = 600.;
pub const USER_TURN_PADDING: f64 = 400.;
pub const DEFAULT_READ_HARD_CAP: f64 = 12000.;
pub const MAX_BRAKING_READS: f64 = 2.;
pub const MAX_BRAKING_FRACTION: f64 = 0.35;
pub const BRAKING_P90_MULT: f64 = 2.;
pub const FOLD_OUTPUT_CAP: f64 = 4500.;

/// 每百万文本 token 的输入、缓存读取、输出参考价，以及可选的价格悬崖。
pub const MODEL_CATALOG: &[(&str, [f64; 3], Option<u64>)] = &[
    ("gpt-5.4", [2.5, 0.25, 15.], Some(272000)),
    ("glm-5.3", [1.4, 0.26, 4.4], None),
    ("glm-5.3-flash", [0.15, 0.03, 0.5], None),
    ("qwen3.8-flash", [0.15, 0.016, 0.47], None),
    ("hy3", [0.14, 0.035, 0.58], None),
    ("hy4-preview", [0.834, 0.042, 2.501], None),
    ("step-3.7-flash", [0.2, 0.04, 1.15], None),
    ("claude-opus-4-6", [5., 0.5, 25.], None),
    ("claude-opus-4-7", [5., 0.5, 25.], None),
    ("gpt-5.4-mini", [0.75, 0.075, 4.5], None),
    ("gpt-4.1-mini", [0.4, 0.1, 1.6], None),
    ("gpt-4o", [2.5, 1.25, 10.], None),
    ("claude-sonnet-4-5", [3., 0.3, 15.], None),
    ("claude-sonnet-4-6", [3., 0.3, 15.], None),
    ("gemini-helium", [1.25, 0.125, 10.], None),
    ("gemini-pro-orchestrator-neon", [1.25, 0.125, 10.], None),
    ("gemini-4-pro", [1.25, 0.125, 10.], None),
    ("gemini-4-flash", [0.3, 0.03, 2.5], None),
    ("gemini-2.5-flash-lite", [0.1, 0.01, 0.4], None),
    ("gemini-2.5-flash", [0.3, 0.03, 2.5], None),
    ("gemini-2.5-pro", [1.25, 0.125, 10.], Some(200000)),
    ("deepseek-flash", [0.15, 0.003, 0.6], None),
    ("deepseek-v4-flash", [0.15, 0.003, 0.6], None),
    ("deepseek-v4.1-flash", [0.15, 0.003, 0.6], None),
    ("deepseek-v4-pro", [0.66, 0.022, 1.98], None),
];
