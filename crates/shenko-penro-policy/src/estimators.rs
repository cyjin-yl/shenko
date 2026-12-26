// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

use crate::{Preset, priors::*, round};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Pool {
    Done,
    Active,
    Fold,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompactionKind {
    #[default]
    Append,
    Delete,
    Fold,
    Native,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Compaction {
    pub kind: CompactionKind,
    pub pool: Option<Pool>,
    pub removed_tokens: u64,
    pub summary_tokens: u64,
    pub removed_summary_tokens: Option<u64>,
    #[serde(default)]
    pub removed_summary_count: usize,
    pub compaction_output_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepStats {
    pub g_mean: f64,
    pub g_p90: f64,
    pub g_max: f64,
}

/// 序列化整个估算器可保留本轮是否已发生过回读、晚到反馈的权重和跨轮步长基线。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionEstimators {
    preset: Preset,
    tau: f64,
    base_tau: f64,
    deltas: Vec<f64>,
    offload_alpha: f64,
    offload_beta: f64,
    ewma_compact_out: f64,
    ewma_summary_ratio: f64,
    ewma_fold_ratio: f64,
    prev_latest: Option<f64>,
    stage_calls: u64,
    done_compactions: f64,
    archive_misses: f64,
    missed_this_turn: bool,
    mixed_ratio: f64,
    carry_steps: f64,
    interval_steps: u64,
    offload_discounts: u64,
}

fn update_tau(previous: f64, target: f64) -> f64 {
    let next = EWMA_TAU_ALPHA * target + (1. - EWMA_TAU_ALPHA) * previous;
    let delta = (next - previous).clamp(-TAU_MAX_STEP_DELTA, TAU_MAX_STEP_DELTA);
    (previous + delta).clamp(TAU_MIN, TAU_MAX)
}

fn update_ratio(previous: f64, sample: f64, min: f64, max: f64) -> f64 {
    (EWMA_RATIO_ALPHA * sample.clamp(min, max) + (1. - EWMA_RATIO_ALPHA) * previous).clamp(min, max)
}

impl SessionEstimators {
    pub fn new(preset: Preset) -> Self {
        Self {
            preset,
            tau: INIT_REUSE_TAU,
            base_tau: INIT_REUSE_TAU,
            deltas: INIT_STEP_DELTAS.to_vec(),
            offload_alpha: INIT_OFFLOAD_ALPHA,
            offload_beta: INIT_OFFLOAD_BETA,
            ewma_compact_out: INIT_COMPACT_OUT,
            ewma_summary_ratio: INIT_SUMMARY_RATIO,
            ewma_fold_ratio: INIT_FOLD_RATIO,
            prev_latest: None,
            stage_calls: 0,
            done_compactions: 0.,
            archive_misses: 0.,
            missed_this_turn: false,
            mixed_ratio: INIT_FOLD_RATIO,
            carry_steps: INIT_REUSE_TAU,
            interval_steps: 0,
            offload_discounts: 0,
        }
    }

    pub fn get_carry_steps(&self) -> u64 {
        round(if self.preset == Preset::Experimental {
            self.carry_steps
        } else {
            self.tau
        }) as u64
    }
    pub fn register_offload(&mut self) -> Option<u64> {
        if self.preset != Preset::Experimental {
            return None;
        }
        self.observe_offload(false);
        Some(self.offload_discounts)
    }
    /// 回读把原试验剩余的权重转给成功计数，调用方对同一次卸载只提交一次。
    pub fn register_reread(&mut self, registered_at: Option<u64>) {
        if self.preset != Preset::Experimental {
            return;
        }
        let Some(elapsed) = self
            .offload_discounts
            .checked_sub(registered_at.unwrap_or(self.offload_discounts))
        else {
            return;
        };
        let cap = OFFLOAD_MAX_EFFECTIVE_N;
        let weight = self
            .offload_beta
            .min(((cap - 1.) / cap).powf(elapsed as f64));
        self.offload_beta -= weight;
        self.offload_alpha += weight;
    }
    pub fn get_tau(&self) -> f64 {
        self.tau
    }
    pub fn get_done_payback_tau(&self) -> f64 {
        self.base_tau
    }
    pub fn get_compact_out(&self) -> f64 {
        self.ewma_compact_out
    }
    pub fn get_summary_ratio(&self) -> f64 {
        self.ewma_summary_ratio
    }
    pub fn get_fold_ratio(&self) -> f64 {
        self.ewma_fold_ratio
    }
    pub fn get_done_miss_rate(&self) -> f64 {
        let trials = if self.preset == Preset::Experimental {
            self.done_compactions.max(1.)
        } else {
            self.done_compactions.clamp(1., 4.)
        };
        (self.archive_misses / trials).min(3.)
    }
    pub fn get_offload_prior(&self) -> f64 {
        let total = self.offload_alpha + self.offload_beta;
        let floor = 1. / (OFFLOAD_MAX_EFFECTIVE_N.min(total) + 2.);
        (self.offload_alpha / total).clamp(floor, OFFLOAD_Q_MAX)
    }
    pub fn on_user_turn(&mut self) {
        let quiet_work = self.preset == Preset::Latest
            && self.stage_calls > 0
            && !self.missed_this_turn
            && self.archive_misses > 0.;
        if quiet_work || (self.preset == Preset::Experimental && !self.missed_this_turn) {
            self.tau = self.base_tau + (self.tau - self.base_tau) * ARCHIVE_FEEDBACK_DECAY;
        }
        if quiet_work {
            self.archive_misses *= ARCHIVE_FEEDBACK_DECAY;
        }
        if self.preset == Preset::Experimental {
            self.decay_feedback();
        }
        self.stage_calls = 0;
        self.missed_this_turn = false;
    }
    pub fn decay_feedback(&mut self) {
        self.archive_misses *= ARCHIVE_FEEDBACK_DECAY;
        self.done_compactions *= ARCHIVE_FEEDBACK_DECAY;
    }
    pub fn reset_step_baseline(&mut self) {
        self.prev_latest = None;
    }
    pub fn on_surface_delta(&mut self, delta_tokens: f64) {
        if let Some(prev) = &mut self.prev_latest {
            *prev = (*prev + delta_tokens).max(0.);
        }
    }
    pub fn observe_step(&mut self, latest_tokens: f64, read_hard_cap: f64) {
        self.interval_steps = self.interval_steps.saturating_add(1);
        self.stage_calls = self.stage_calls.saturating_add(1);
        if let Some(prev) = self.prev_latest
            && latest_tokens > prev
        {
            self.deltas.push(read_hard_cap.min(latest_tokens - prev));
            if self.deltas.len() > DELTA_WINDOW_LEN {
                self.deltas.remove(0);
            }
        }
        self.prev_latest = Some(latest_tokens);
    }
    /// 返回 false 表示实验预设已计入本轮的归档未命中。
    pub fn observe_reuse(&mut self, distance_steps: f64, archive_miss: bool) -> bool {
        if archive_miss {
            if self.preset == Preset::Experimental && self.missed_this_turn {
                return false;
            }
            self.missed_this_turn = true;
            self.archive_misses += 1.;
        }
        if distance_steps > 0. {
            let bounded = if !archive_miss && self.stage_calls > 0 {
                distance_steps.min(self.stage_calls as f64)
            } else {
                distance_steps
            };
            let mapped = bounded.min(TAU_MAX) / std::f64::consts::LN_2;
            let target = if archive_miss {
                self.tau * ARCHIVE_MISS_BOOST
            } else {
                mapped
            };
            self.tau = update_tau(self.tau, target);
            if !archive_miss {
                self.base_tau = update_tau(self.base_tau, mapped);
            }
        }
        true
    }
    pub fn observe_offload(&mut self, reread: bool) {
        let total = self.offload_alpha + self.offload_beta;
        if total + 1. > OFFLOAD_MAX_EFFECTIVE_N {
            let scale = (OFFLOAD_MAX_EFFECTIVE_N - 1.) / total;
            if self.preset == Preset::Experimental {
                self.offload_discounts = self.offload_discounts.saturating_add(1);
            }
            self.offload_alpha *= scale;
            self.offload_beta *= scale;
        }
        if reread {
            self.offload_alpha += 1.;
        } else {
            self.offload_beta += 1.;
        }
    }
    pub fn observe_compaction(&mut self, obs: &Compaction) {
        let paper = self.preset == Preset::PaperV1;
        let experimental = self.preset == Preset::Experimental;
        if experimental && self.interval_steps > 0 {
            self.carry_steps =
                0.7 * self.carry_steps + 0.3 * MAX_CARRY_STEPS.min(self.interval_steps as f64);
            self.interval_steps = 0;
        }
        if obs.kind == CompactionKind::Native {
            return;
        }
        if (obs.removed_tokens != 0 || obs.summary_tokens != 0)
            && (obs.pool == Some(Pool::Done)
                || (obs.kind == CompactionKind::Append && obs.pool.is_none()))
        {
            if experimental {
                self.decay_feedback();
            }
            self.done_compactions += 1.;
        }
        if obs.kind == CompactionKind::Delete {
            return;
        }
        let out = obs.compaction_output_tokens.unwrap_or(obs.summary_tokens);
        if out > 0 && (paper || obs.kind != CompactionKind::Fold) {
            self.ewma_compact_out = update_ratio(
                self.ewma_compact_out,
                out as f64,
                COMPACT_OUT_MIN,
                COMPACT_OUT_MAX,
            );
        }
        if obs.removed_tokens == 0 || obs.summary_tokens == 0 {
            return;
        }
        let removed = obs.removed_tokens as f64;
        let ratio = obs.summary_tokens as f64 / removed;
        if obs.kind == CompactionKind::Fold {
            let mixed = matches!(obs.pool, Some(Pool::Active | Pool::Done));
            let summaries = obs
                .removed_summary_tokens
                .map_or(if mixed { removed / 2. } else { removed }, |s| s as f64);
            if !paper && summaries > 0. && summaries < removed {
                let incremental =
                    obs.summary_tokens as f64 - self.expected_summary_out(removed - summaries);
                self.mixed_ratio +=
                    EWMA_RATIO_ALPHA * ((incremental / summaries).clamp(0., 2.) - self.mixed_ratio);
                return;
            }
            self.ewma_fold_ratio = update_ratio(
                self.ewma_fold_ratio,
                ratio,
                FOLD_RATIO_MIN,
                if paper { FOLD_RATIO_MAX } else { 2. },
            );
        } else {
            self.ewma_summary_ratio = update_ratio(
                self.ewma_summary_ratio,
                ratio,
                SUMMARY_RATIO_MIN,
                SUMMARY_RATIO_MAX,
            );
        }
    }
    pub fn get_step_stats(&self) -> StepStats {
        let mut sorted = if self.deltas.is_empty() {
            INIT_STEP_DELTAS.to_vec()
        } else {
            self.deltas.clone()
        };
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        StepStats {
            g_mean: sorted.iter().sum::<f64>() / n as f64,
            g_p90: sorted[(0.9 * n as f64).floor() as usize],
            g_max: sorted[n - 1],
        }
    }
    pub fn get_braking_margin(&self, usable_window: f64, read_hard_cap: f64) -> f64 {
        let stats = self.get_step_stats();
        let upper =
            round(MAX_BRAKING_FRACTION * usable_window).min(MAX_BRAKING_READS * read_hard_cap);
        let raw = round(BRAKING_P90_MULT * stats.g_p90).max(stats.g_max) + USER_TURN_PADDING;
        raw.max(upper.min(read_hard_cap)).min(upper)
    }
    pub fn expected_summary_out(&self, removed_tokens: f64) -> f64 {
        COMPACT_OUT_MAX.min(round(removed_tokens * self.ewma_summary_ratio))
    }
    pub fn expected_fold_out(&self, summary_tokens: f64, mixed: bool) -> f64 {
        let ratio = if mixed && self.preset != Preset::PaperV1 {
            self.mixed_ratio
        } else {
            self.ewma_fold_ratio
        };
        FOLD_OUTPUT_CAP.min(round(summary_tokens * ratio))
    }
}
