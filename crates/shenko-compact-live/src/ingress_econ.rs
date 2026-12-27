// SPDX-License-Identifier: Apache-2.0
// Penro Loop (Xiangjin Xie)，经 dsh-live-compact 06db77a5 penro-policy.js 移植。
// 使用 Penro 的阈值与显式先验快照，不维护会话估计器。见 NOTICE。
use serde::{Deserialize, Serialize};
use shenko_penro_policy::{policy, priors};

pub(crate) const PREVIEW: u32 = priors::DEFAULT_PREVIEW_TOKENS as u32;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IngressEconomics {
    /// 未缓存输入、缓存输入、输出的相对价格。
    pub rates: [f64; 3],
    pub cache_write_multiplier: f64,
    pub carry_calls: u32,
    pub reread_probability: f64,
    pub read_hard_cap_tokens: u32,
}

impl Default for IngressEconomics {
    fn default() -> Self {
        let defaults = policy::Ingress::default();
        Self {
            rates: defaults.rates,
            cache_write_multiplier: defaults.cache_write_multiplier,
            carry_calls: priors::INIT_REUSE_TAU as u32,
            reread_probability: defaults.q_offload,
            read_hard_cap_tokens: defaults.read_hard_cap as u32,
        }
    }
}

impl IngressEconomics {
    pub(crate) fn valid(&self) -> bool {
        let [input, cached, output] = self.rates;
        self.rates.iter().all(|r| r.is_finite())
            && input >= cached
            && cached > 0.
            && output >= 0.
            && self.cache_write_multiplier.is_finite()
            && self.cache_write_multiplier > 0.
            && (0.0..=1.0).contains(&self.reread_probability)
            && self.carry_calls <= priors::MAX_CARRY_STEPS as u32
            && self.read_hard_cap_tokens >= 2 * PREVIEW
    }

    fn snapshot(&self, latest: u32) -> policy::Ingress {
        policy::Ingress {
            rates: self.rates,
            cache_write_multiplier: self.cache_write_multiplier,
            latest_tokens: f64::from(latest),
            carry_calls: f64::from(self.carry_calls),
            q_offload: self.reread_probability,
            read_hard_cap: f64::from(self.read_hard_cap_tokens),
        }
    }

    pub fn compute_bash_ingress_threshold(&self, latest: u32) -> u32 {
        policy::compute_bash_ingress_threshold(
            &self.snapshot(latest),
            priors::DEFAULT_PREVIEW_TOKENS,
        ) as u32
    }

    pub(crate) fn should_offload_measured_ingress(
        &self,
        latest: u32,
        total: u32,
        preview: u32,
        body: u32,
    ) -> bool {
        policy::should_offload_measured_ingress(
            &self.snapshot(latest),
            f64::from(total),
            f64::from(preview),
            Some(f64::from(body)),
        )
    }
}

pub(crate) fn meets_floor(total: u32, preview: u32, body: u32) -> bool {
    f64::from(total)
        >= 2. * policy::measured_preview_floor_base(f64::from(preview), Some(f64::from(body)))
}
