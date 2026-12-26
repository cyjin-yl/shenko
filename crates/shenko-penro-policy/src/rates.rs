// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

use crate::priors::MODEL_CATALOG;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum PricingMode {
    #[default]
    Auto,
    Rates([f64; 3]),
}

pub const FALLBACK_RATES: [f64; 3] = [10., 1., 50.];

fn card(key: &str) -> Option<([f64; 3], Option<u64>)> {
    MODEL_CATALOG
        .iter()
        .find(|c| c.0 == key)
        .map(|c| (c.1, c.2))
}

pub fn normalize_model_id(model: &str) -> String {
    static SUFFIX: LazyLock<Result<Regex, regex::Error>> = LazyLock::new(|| {
        let month = "(?:0[1-9]|1[0-2])";
        let day = "(?:0[1-9]|[12][0-9]|3[01])";
        Regex::new(&format!(
            "-(?:(?:20[0-9]{{2}}|preview|exp)-{month}-{day}|(?:20[0-9]{{2}})?{month}{day})$"
        ))
    });
    let bare = model.rsplit('/').next().unwrap_or_default().to_lowercase();
    if card(&bare).is_some() {
        bare
    } else {
        match &*SUFFIX {
            Ok(pattern) => pattern.replace(&bare, "").into_owned(),
            // 模式不可用时保留完整型号，以免误匹配另一张价卡。
            Err(_) => bare,
        }
    }
}

pub fn resolve_pricing_cliff(model: &str) -> Option<u64> {
    card(&normalize_model_id(model))?.1
}

fn family(key: &str, prefix: &str) -> bool {
    key.strip_prefix(prefix)
        .is_some_and(|s| !s.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_'))
}

pub fn resolve_price_rates(
    model: &str,
    mode: PricingMode,
    host: Option<[f64; 3]>,
) -> Result<[f64; 3], &'static str> {
    let valid =
        |p: &[f64; 3]| p.iter().all(|n| n.is_finite() && *n >= 0.) && p[1] > 0. && p[0] >= p[1];
    if let PricingMode::Rates(p) = mode {
        return valid(&p).then_some(p).ok_or("Invalid priceRates");
    }
    if let Some(p) = host.filter(valid) {
        return Ok(p);
    }
    let key = normalize_model_id(model);
    let proxy = if key.strip_prefix("gemini-4-").is_some_and(|s| !s.is_empty()) {
        if key.contains("flash") {
            "gemini-4-flash"
        } else {
            "gemini-4-pro"
        }
    } else if family(&key, "step-5") {
        "step-3.7-flash"
    } else if family(&key, "hy4") || family(&key, "tencent-hy4") {
        "hy4-preview"
    } else {
        ""
    };
    Ok(card(&key)
        .or_else(|| card(proxy))
        .map_or(FALLBACK_RATES, |c| c.0))
}
