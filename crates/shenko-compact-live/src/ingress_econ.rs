// SPDX-License-Identifier: Apache-2.0
// Penro Loop (Xiangjin Xie)，经 dsh-live-compact 06db77a5 penro-policy.js 移植。
// Rust 版使用显式价格与先验快照，不维护会话估计器。见 NOTICE。
use serde::{Deserialize, Serialize};

pub(crate) const READ_CAP: u32 = 12_000;
pub(crate) const PREVIEW: u32 = 650;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct IngressEconomics {
    /// 未缓存输入、缓存输入、输出的相对价格。
    pub rates: [f64; 3],
    pub cache_write_multiplier: f64,
    pub carry_calls: u32,
    pub reread_probability: f64,
}

impl Default for IngressEconomics {
    fn default() -> Self {
        Self {
            rates: [10., 1., 50.],
            cache_write_multiplier: 1.,
            carry_calls: 10,
            reread_probability: 0.1,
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
            && self.carry_calls <= 128
    }

    fn input_factor(&self) -> f64 {
        self.rates[0] * self.cache_write_multiplier / self.rates[1].max(1e-9)
    }

    fn compute_rework_cost(&self, latest: u32, item: u32) -> f64 {
        let input = self.input_factor();
        let output = self.rates[2] / self.rates[1].max(1e-9);
        (f64::from(latest) + output * 350. + (input - 1.).max(0.) * 400. + input * f64::from(item))
            .round()
            .max(1.)
    }

    pub fn compute_bash_ingress_threshold(&self, latest: u32) -> u32 {
        let carry = self.input_factor() + f64::from(self.carry_calls);
        let raw = f64::from(PREVIEW)
            + self.reread_probability * self.compute_rework_cost(latest, 1000) / carry.max(1e-9);
        (raw.round() as u32).clamp(2 * PREVIEW, READ_CAP)
    }

    pub(crate) fn should_offload_measured_ingress(
        &self,
        latest: u32,
        total: u32,
        preview: u32,
        body: u32,
    ) -> bool {
        let carry = self.input_factor() + f64::from(self.carry_calls);
        meets_floor(total, preview, body)
            && f64::from(total.saturating_sub(preview)) * carry
                > self.reread_probability * self.compute_rework_cost(latest, total.min(READ_CAP))
    }
}

pub(crate) fn meets_floor(total: u32, preview: u32, body: u32) -> bool {
    total / 2 >= preview.max(body.saturating_add(90))
}
