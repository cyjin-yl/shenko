// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

pub const DEFAULT_ACTIVE_WORK_HYSTERESIS: f64 = 2.;
pub const FIDELITY_CONTRACT: &str = "Preserve the latest request and all binding constraints.
Keep exact names, numbers, units and source references.
Distinguish observations from assumptions and proposals.
Record unresolved questions, failures and next actions.
Check original evidence before correcting a fact.";

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    #[default]
    #[serde(alias = "vnext")]
    Latest,
    PaperV1,
    Experimental,
}

pub fn resolve_preset(value: &str) -> Result<Preset, &'static str> {
    match value {
        "latest" | "vnext" => Ok(Preset::Latest),
        "paper-v1" => Ok(Preset::PaperV1),
        "experimental" => Ok(Preset::Experimental),
        _ => Err("Unknown preset. Choose latest, vnext, experimental or paper-v1."),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyOptions {
    pub preset: Preset,
    pub lambda: Option<f64>,
    pub conservatism: Option<f64>,
    pub active_work_hysteresis: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicySettings {
    pub preset: Preset,
    pub lambda: f64,
    pub active_work_hysteresis: f64,
}

pub fn policy_settings(
    options: PolicyOptions,
    default_lambda: f64,
) -> Result<PolicySettings, &'static str> {
    let preset = options.preset;
    if preset == Preset::PaperV1 {
        return Ok(PolicySettings {
            preset,
            lambda: 1.,
            active_work_hysteresis: DEFAULT_ACTIVE_WORK_HYSTERESIS,
        });
    }
    let active_work_hysteresis = options
        .active_work_hysteresis
        .unwrap_or(DEFAULT_ACTIVE_WORK_HYSTERESIS);
    if !active_work_hysteresis.is_finite() || active_work_hysteresis <= 0. {
        return Err("Invalid activeWorkHysteresis: expected a positive finite number");
    }
    if let (Some(a), Some(b)) = (options.lambda, options.conservatism)
        && a != b
    {
        return Err("Conflicting conservatism and lambda");
    }
    let lambda = options
        .conservatism
        .or(options.lambda)
        .unwrap_or(default_lambda);
    if !lambda.is_finite() || lambda <= 0. {
        return Err("Invalid conservatism");
    }
    Ok(PolicySettings {
        preset,
        lambda,
        active_work_hysteresis,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub enum Conservatism {
    #[default]
    Auto,
    Light,
    Standard,
    Lambda(f64),
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelTier {
    pub lambda: f64,
    pub active_work_hysteresis: f64,
    pub fidelity_contract: bool,
}

pub fn resolve_model_conservatism(model: &str, setting: Conservatism) -> ModelTier {
    static LIGHT: LazyLock<Result<Regex, regex::Error>> =
        LazyLock::new(|| Regex::new(r"(?-u)\b(?:flash|lite|mini|haiku|nano|small|step-5)\b"));
    let model = crate::rates::normalize_model_id(model);
    // 模式不可用时，自动分档采用保守系数，显式设置始终优先。
    let light = match &*LIGHT {
        Ok(pattern) => pattern.is_match(&model),
        Err(_) => true,
    };
    let lambda = match setting {
        Conservatism::Light => 2.,
        Conservatism::Auto if light || (model.contains("deepseek") && model.contains("flash")) => {
            2.
        }
        Conservatism::Lambda(v) if v.is_finite() && v > 0. => v,
        _ => 1.,
    };
    ModelTier {
        lambda,
        active_work_hysteresis: DEFAULT_ACTIVE_WORK_HYSTERESIS,
        fidelity_contract: lambda >= 2.,
    }
}
