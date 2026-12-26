// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

pub use crate::fold::{deletion_boundary_error, validate_deletion_boundary};
use crate::{
    Compaction, CompactionKind, Pool, Preset, SessionEstimators,
    estimators::StepStats,
    presets::{PolicyOptions, PolicySettings, policy_settings},
    priors::*,
    rates::{FALLBACK_RATES, PricingMode, resolve_price_rates},
    round,
};
use serde::{Deserialize, Serialize};

pub fn compute_fixed_compaction_cost(
    [input, cached, output]: [f64; 3],
    cw: f64,
    input_after: f64,
    compact_output: f64,
    suffix: f64,
) -> f64 {
    let effective = cached.max(1e-9);
    let rewrite = ((input * cw - cached) / effective).max(0.);
    round(input_after.max(0.) + output / effective * compact_output + rewrite * suffix).max(1.)
}

pub fn compute_rework_cost(
    [input, cached, output]: [f64; 3],
    cw: f64,
    latest: f64,
    item: f64,
) -> f64 {
    let effective = cached.max(1e-9);
    let reload = input * cw / effective;
    round(
        latest.max(0.)
            + output / effective * ROUNDTRIP_OUT_TOKENS
            + (reload - 1.).max(0.) * ROUNDTRIP_IN_TOKENS
            + reload * item.max(0.),
    )
    .max(1.)
}

pub fn measured_preview_floor_base(actual: f64, content: Option<f64>) -> f64 {
    content.map_or(actual, |v| actual.max(v + PREVIEW_METADATA_FLOOR_TOKENS))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Ingress {
    pub rates: [f64; 3],
    pub cache_write_multiplier: f64,
    pub latest_tokens: f64,
    pub carry_calls: f64,
    pub q_offload: f64,
    pub read_hard_cap: f64,
}
impl Default for Ingress {
    fn default() -> Self {
        Self {
            rates: FALLBACK_RATES,
            cache_write_multiplier: 1.,
            latest_tokens: 0.,
            carry_calls: 0.,
            q_offload: INIT_OFFLOAD_ALPHA / (INIT_OFFLOAD_ALPHA + INIT_OFFLOAD_BETA),
            read_hard_cap: DEFAULT_READ_HARD_CAP,
        }
    }
}
impl Ingress {
    fn carry_factor(&self) -> f64 {
        self.rates[0] * self.cache_write_multiplier / self.rates[1].max(1e-9)
            + self.carry_calls.max(0.)
    }
    fn expected_cost(&self, item: f64) -> f64 {
        self.q_offload.clamp(0., 1.)
            * compute_rework_cost(
                self.rates,
                self.cache_write_multiplier,
                self.latest_tokens,
                item,
            )
    }
}
pub fn compute_bash_ingress_threshold(input: &Ingress, preview: f64) -> f64 {
    let raw =
        preview + input.expected_cost(DEFAULT_RELOAD_SLICE_TOKENS) / input.carry_factor().max(1e-9);
    input.read_hard_cap.min((2. * preview).max(round(raw)))
}
pub fn should_offload_measured_ingress(
    input: &Ingress,
    total: f64,
    actual: f64,
    content: Option<f64>,
) -> bool {
    let delta = total - actual;
    delta > 0.
        && total >= 2. * measured_preview_floor_base(actual, content)
        && delta * input.carry_factor() > input.expected_cost(total.min(input.read_hard_cap))
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum NodeKind {
    User,
    Work,
    Summary,
    Other,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub id: String,
    pub kind: NodeKind,
    pub tokens: u64,
    pub complete: bool,
}
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub completed_nodes: Vec<Node>,
    pub active_work_nodes: Vec<Node>,
    pub summary_nodes: Vec<Node>,
    pub completed_tokens: f64,
    pub active_total_tokens: f64,
    pub summary_tokens: f64,
    pub summary_count: usize,
    pub post_done_suffix_tokens: f64,
    pub post_work_suffix_tokens: f64,
    pub post_summary_suffix_tokens: f64,
}
fn tokens(nodes: &[Node]) -> f64 {
    nodes.iter().map(|n| n.tokens as f64).sum()
}
fn ids(nodes: &[Node]) -> Vec<String> {
    nodes.iter().map(|n| n.id.clone()).collect()
}

pub fn inventory_context(nodes: &[Node]) -> Inventory {
    let user = nodes
        .iter()
        .rposition(|n| n.kind == NodeKind::User)
        .unwrap_or(0);
    let mut inv = Inventory::default();
    // 从第一次实际改写起计费。未完成的组始终保留，即使它属于正在折叠的类型。
    for (i, node) in nodes.iter().enumerate() {
        let summary = node.complete && node.kind == NodeKind::Summary;
        let work = node.complete && node.kind == NodeKind::Work;
        let done = work && i < user;
        if !inv.summary_nodes.is_empty() && !summary {
            inv.post_summary_suffix_tokens += node.tokens as f64;
        }
        if !inv.completed_nodes.is_empty() && !done {
            inv.post_done_suffix_tokens += node.tokens as f64;
        }
        if (!inv.completed_nodes.is_empty() || !inv.active_work_nodes.is_empty()) && !work {
            inv.post_work_suffix_tokens += node.tokens as f64;
        }
        if summary {
            inv.summary_nodes.push(node.clone());
        } else if done {
            inv.completed_nodes.push(node.clone());
        } else if work {
            inv.active_work_nodes.push(node.clone());
        }
    }
    inv.completed_tokens = tokens(&inv.completed_nodes);
    inv.active_total_tokens = tokens(&inv.active_work_nodes);
    inv.summary_tokens = tokens(&inv.summary_nodes);
    inv.summary_count = inv.summary_nodes.len();
    inv
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionInput {
    pub nodes: Vec<Node>,
    pub latest_tokens: u64,
}
#[derive(Debug, Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    #[default]
    None,
    Done,
    Active,
    Fold,
    Urgent,
    Cliff,
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionOutput {
    pub should_notify: bool,
    pub mode: Decision,
    pub urgent: bool,
    pub piggyback_fold: bool,
    pub emergency_tail_relaxed: bool,
    pub tau_steps: f64,
    pub braking_margin: f64,
    pub protected_count: usize,
    pub protected_tokens: f64,
    pub active_older_tokens: f64,
    pub inventory: Inventory,
    pub removable_tokens: f64,
    pub candidate_ids: Vec<String>,
    pub authorized_ids: Vec<String>,
    pub authorized_work_ids: Vec<String>,
    pub authorized_summary_ids: Vec<String>,
    pub fold_only_authorized: bool,
    pub allowed_up_to_id: Option<String>,
    pub protected_tail_start_id: Option<String>,
    pub notice: String,
    cooldown: Option<Cooldown>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
enum Cooldown {
    Urgent(f64),
    Cliff(f64),
}

// 上游 toFixed 对精确中点向上取整。融合乘加保留十进制缩放前的二进制误差。
fn fixed(value: f64, scale: f64) -> f64 {
    let lower = (value * scale).floor();
    if value.mul_add(scale, -lower) >= 0.5 {
        (lower + 1.) / scale
    } else {
        lower / scale
    }
}

pub fn render_decision_notice(d: &DecisionOutput) -> String {
    if !d.should_notify {
        return String::new();
    }
    let k = fixed(d.removable_tokens / 1000., 10.);
    let count = d.inventory.summary_count;
    if d.mode == Decision::Fold {
        return format!("[Penro Loop] {count} summaries ({k:.1}K) eligible to fold.");
    }
    let extra = if d.piggyback_fold {
        format!(" (+ piggyback fold {count} summaries)")
    } else {
        String::new()
    };
    let mode = format!("{:?}", d.mode).to_ascii_lowercase();
    format!(
        "[Penro Loop] {mode}: {} nodes ({k:.1}K) eligible up to {}{extra}.",
        d.candidate_ids.len(),
        d.allowed_up_to_id.as_deref().unwrap_or_default()
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyConfig {
    pub usable_window: u64,
    pub rates: [f64; 3],
    pub cache_write_multiplier: f64,
    pub read_hard_cap_tokens: u64,
    pub cliff: Option<u64>,
    pub cliff_multiplier: f64,
    pub options: PolicyOptions,
}
impl PolicyConfig {
    pub fn new(usable_window: u64) -> Self {
        Self {
            usable_window,
            rates: FALLBACK_RATES,
            cache_write_multiplier: 1.,
            read_hard_cap_tokens: DEFAULT_READ_HARD_CAP as u64,
            cliff: None,
            cliff_multiplier: DEFAULT_CLIFF_MULT,
            options: PolicyOptions::default(),
        }
    }
    fn settings(&self) -> Result<PolicySettings, &'static str> {
        resolve_price_rates("", PricingMode::Rates(self.rates), None)?;
        if self.usable_window == 0
            || self.read_hard_cap_tokens == 0
            || !self.cache_write_multiplier.is_finite()
            || self.cache_write_multiplier < 0.
            || !self.cliff_multiplier.is_finite()
        {
            return Err("Invalid policy limits or multiplier");
        }
        policy_settings(self.options, 1.)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RentInput {
    pub pool: Pool,
    pub input_tokens: f64,
    pub saved_tokens: f64,
    pub usable_window: f64,
}
type RentCost<'a> = &'a dyn Fn(RentInput) -> f64;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PolicyController {
    cfg: PolicyConfig,
    settings: PolicySettings,
    est: SessionEstimators,
    rent_done: f64,
    rent_active: f64,
    rent_summary: f64,
    rent_mixed: f64,
    just_compacted: bool,
    last_urgent_headroom: Option<f64>,
    last_cliff_headroom: Option<f64>,
    active_split_unlocked: bool,
    fold_only_latch: bool,
}

/// 选中的工作前缀由 completed + active[..end] 唯一确定。单独折叠摘要时 end 无效。
#[derive(Default)]
struct Choice {
    mode: Decision,
    end: usize,
    piggyback: bool,
    relaxed: bool,
}
impl Choice {
    fn work(mode: Decision, end: usize, piggyback: bool) -> Self {
        Self {
            mode,
            end,
            piggyback,
            relaxed: false,
        }
    }
    fn fold() -> Self {
        Self {
            mode: Decision::Fold,
            ..Self::default()
        }
    }
}

struct Economics {
    best_k: usize,
    net_done: f64,
    net_both: f64,
    net_fold: f64,
    mixed_net: f64,
    fixed_done: f64,
    active_cost: f64,
    fold_cost: f64,
    done_due: bool,
    active_due: bool,
    fold_due: bool,
    piggy_done: bool,
    piggy_active: bool,
}

impl PolicyController {
    pub fn new(cfg: PolicyConfig) -> Result<Self, &'static str> {
        let settings = cfg.settings()?;
        Ok(Self {
            cfg,
            settings,
            est: SessionEstimators::new(settings.preset),
            rent_done: 0.,
            rent_active: 0.,
            rent_summary: 0.,
            rent_mixed: 0.,
            just_compacted: false,
            last_urgent_headroom: None,
            last_cliff_headroom: None,
            active_split_unlocked: false,
            fold_only_latch: false,
        })
    }
    pub fn config(&self) -> &PolicyConfig {
        &self.cfg
    }
    pub fn settings(&self) -> &PolicySettings {
        &self.settings
    }
    pub fn estimators(&self) -> &SessionEstimators {
        &self.est
    }
    pub fn update_config(&mut self, cfg: PolicyConfig) -> Result<(), &'static str> {
        let settings = cfg.settings()?;
        if settings.preset != self.settings.preset {
            return Err("Create a new controller to switch presets");
        }
        if cfg.usable_window != self.cfg.usable_window {
            self.last_urgent_headroom = None;
        }
        if cfg.cliff != self.cfg.cliff {
            self.last_cliff_headroom = None;
        }
        self.settings = settings;
        self.cfg = cfg;
        Ok(())
    }
    pub fn update_rates(&mut self, rates: [f64; 3]) -> Result<(), &'static str> {
        self.update_config(PolicyConfig { rates, ..self.cfg })
    }
    pub fn get_carry_steps(&self) -> u64 {
        self.est.get_carry_steps()
    }
    pub fn register_offload(&mut self) -> Option<u64> {
        self.est.register_offload()
    }
    pub fn register_reread(&mut self, registered_at: Option<u64>) {
        self.est.register_reread(registered_at);
    }
    pub fn get_compact_out(&self) -> f64 {
        self.est.get_compact_out()
    }
    pub fn get_active_rent(&self) -> f64 {
        self.rent_active
    }
    pub fn get_reuse_tau(&self) -> f64 {
        self.est.get_tau()
    }
    pub fn get_offload_prior(&self) -> f64 {
        self.est.get_offload_prior()
    }
    pub fn get_summary_ratio(&self) -> f64 {
        self.est.get_summary_ratio()
    }
    pub fn on_user_turn(&mut self) {
        self.est.on_user_turn();
        self.fold_only_latch = false;
        self.reset_active();
        self.last_cliff_headroom = None;
    }
    pub fn on_reuse_observed(&mut self, distance_steps: f64, archive_miss: bool) -> bool {
        self.est.observe_reuse(distance_steps, archive_miss)
    }
    pub fn on_offload_outcome(&mut self, reread: bool) {
        self.est.observe_offload(reread);
    }
    pub fn reset_step_baseline(&mut self) {
        self.est.reset_step_baseline();
    }
    pub fn on_surface_delta(&mut self, delta_tokens: f64) {
        self.est.on_surface_delta(delta_tokens);
    }
    pub fn on_local_work_pruned(&mut self, pool: Pool, remaining: f64, removed: f64) {
        let fraction = (remaining / (remaining + removed.max(0.)).max(1.)).clamp(0., 1.);
        match pool {
            Pool::Done => self.rent_done *= fraction,
            Pool::Active => self.rent_active *= fraction,
            Pool::Fold => (),
        }
    }
    fn reset_active(&mut self) {
        self.rent_active = 0.;
        self.active_split_unlocked = false;
    }
    fn reset_folds(&mut self) {
        self.rent_summary = 0.;
        self.rent_mixed = 0.;
        self.fold_only_latch = false;
    }
    /// 仅在整批提交成功后调用一次。转移组只学习一次，净变化也只校正一次。
    pub fn on_fold_committed(&mut self, batch: &crate::ValidatedFold) {
        let mut delta = 0.;
        for ev in &batch.observations {
            self.on_compacted(ev);
            delta += ev.summary_tokens as f64 - ev.removed_tokens as f64;
        }
        self.on_surface_delta(delta);
    }
    pub fn on_compacted(&mut self, ev: &Compaction) {
        self.just_compacted = true;
        let reset = ev.kind == CompactionKind::Native
            || (ev.kind == CompactionKind::Append
                && ev.removed_tokens == 0
                && ev.summary_tokens == 0);
        self.est.observe_compaction(ev);
        if reset
            || ev.removed_summary_count > 0
            || ev.kind == CompactionKind::Fold
            || ev.pool == Some(Pool::Fold)
        {
            self.reset_folds();
        }
        match ev.pool {
            Some(Pool::Fold) => (),
            None if ev.kind == CompactionKind::Fold => (),
            Some(Pool::Done) => self.rent_done = 0.,
            _ => {
                self.rent_done = 0.;
                self.reset_active();
            }
        }
        self.last_urgent_headroom = None;
        self.last_cliff_headroom = None;
    }

    // 逐前缀枚举，至少留下最后一步。往返概率有上限，逐项重载期望没有截断。
    fn active_optimum(&self, inv: &Inventory, latest: f64, reload: f64) -> (usize, f64) {
        let n = inv.active_work_nodes.len();
        let tau = self.est.get_tau();
        let (mut best_k, mut best_value, mut expected) = (0, 0., 0.);
        let (mut cum_d, mut cum_q, mut cum_reload) = (0., 0., 0.);
        for k in 1..n {
            let size = inv.active_work_nodes[k - 1].tokens as f64;
            let q = (-((n - k) as f64) / tau).exp();
            cum_d += size;
            cum_q += q;
            cum_reload += q * size.min(self.cfg.read_hard_cap_tokens as f64);
            let base = compute_rework_cost(
                self.cfg.rates,
                self.cfg.cache_write_multiplier,
                latest - cum_d,
                0.,
            );
            let rework = cum_q.min(1.) * base + (reload + tau) * cum_reload;
            let value = tau * (cum_d * (1. - self.est.get_summary_ratio())) - rework;
            if value > best_value {
                best_value = value;
                best_k = k;
                expected = rework;
            }
        }
        (best_k, expected)
    }

    fn economics(
        &mut self,
        inv: &Inventory,
        latest: f64,
        cost: Option<RentCost<'_>>,
    ) -> Result<Economics, &'static str> {
        let cfg = self.cfg;
        let [input, cached, output] = cfg.rates;
        let cw = cfg.cache_write_multiplier;
        let effective = cached.max(1e-9);
        let reload = input * cw / effective;
        let (best_k, rework) = self.active_optimum(inv, latest, reload);
        let older = tokens(&inv.active_work_nodes[..best_k]);
        let both = inv.completed_tokens + older;
        let net_work = |size: f64| (size - self.est.expected_summary_out(size)).max(0.);
        let net_done = net_work(inv.completed_tokens);
        let net_active = net_work(older);
        let net_both = net_work(both);
        let fold_out = self.est.expected_fold_out(inv.summary_tokens, false);
        let net_fold = inv.summary_tokens - fold_out;
        let compact_out = self.est.get_compact_out();
        let lambda = self.settings.lambda;
        let paper = self.settings.preset == Preset::PaperV1;
        let incremental = if paper {
            (fold_out - compact_out).max(0.)
        } else {
            self.est.expected_fold_out(inv.summary_tokens, true)
        };
        let mixed_net = if paper {
            net_fold
        } else {
            inv.summary_tokens - incremental
        };
        let rent = |pool, saved_tokens| {
            if saved_tokens <= 0. {
                return Ok(0.);
            }
            let value = cost.map_or(saved_tokens, |f| {
                f(RentInput {
                    pool,
                    input_tokens: latest,
                    saved_tokens,
                    usable_window: cfg.usable_window as f64,
                })
            });
            if value.is_finite() && value >= 0. {
                Ok(value)
            } else {
                Err("Invalid rentCost result")
            }
        };
        let done_rent = rent(Pool::Done, net_done)?;
        let active_rent = rent(Pool::Active, net_active)?;
        let fold_rent = rent(Pool::Fold, net_fold)?;
        let mixed_rent = if mixed_net == net_fold {
            fold_rent
        } else {
            rent(Pool::Fold, mixed_net)?
        };
        self.rent_done += done_rent;
        self.rent_active += active_rent;
        if inv.summary_count >= 2 {
            self.rent_summary += fold_rent;
            self.rent_mixed += mixed_rent;
        } else {
            self.reset_folds();
        }

        let suffix_done = SUFFIX_TEXT_TOKENS + inv.post_done_suffix_tokens;
        let suffix_active = SUFFIX_TEXT_TOKENS
            + inv.post_work_suffix_tokens
            + tokens(&inv.active_work_nodes[best_k..]);
        let fixed = |out, suffix| compute_fixed_compaction_cost(cfg.rates, cw, latest, out, suffix);
        let done_base = fixed(compact_out, suffix_done);
        let fixed_done = lambda * done_base;
        let active_cost = lambda * (fixed(compact_out, suffix_active) + round(rework));
        let fold_cost = lambda
            * fixed(
                fold_out,
                SUFFIX_TEXT_TOKENS + inv.post_summary_suffix_tokens,
            );
        let misses = self.est.get_done_miss_rate();
        let done_rework = if misses > 0. {
            round(
                misses
                    * compute_rework_cost(
                        cfg.rates,
                        cw,
                        latest - inv.completed_tokens,
                        DEFAULT_RELOAD_SLICE_TOKENS,
                    ),
            )
        } else {
            0.
        };
        let done_cost = lambda * (done_base + done_rework);
        let payback = |tau| MIN_PAYBACK_CALLS.max(round(PAYBACK_TAU_MULT * tau));
        let calls = payback(self.est.get_tau());
        let combined_rent = if cost.is_some() {
            active_rent + done_rent
        } else {
            net_both
        };
        let ready = !self.just_compacted;
        let done_due = ready
            && net_done > 0.
            && self.rent_done >= done_cost
            && done_rent * payback(self.est.get_done_payback_tau()) >= done_cost;
        let active_due = ready
            && older > 0.
            && net_both > 0.
            && combined_rent * calls >= active_cost
            && (self.rent_active >= self.settings.active_work_hysteresis * active_cost
                || (self.active_split_unlocked && self.rent_active >= active_cost));
        let fold_due = ready
            && inv.summary_count >= 2
            && net_fold > 0.
            && self.rent_summary >= fold_cost
            && fold_rent * calls >= fold_cost;
        let piggy = |deleted: f64, suffix: f64| {
            let work_suffix = (suffix - SUFFIX_TEXT_TOKENS).max(0.);
            let extra = (inv.post_summary_suffix_tokens - deleted - work_suffix).max(0.);
            let delta = round(output / effective * incremental + (reload - 1.).max(0.) * extra);
            inv.summary_count >= 2 && mixed_net > 0. && self.rent_mixed >= lambda * delta.max(1.)
        };
        Ok(Economics {
            best_k,
            net_done,
            net_both,
            net_fold,
            mixed_net,
            fixed_done,
            active_cost,
            fold_cost,
            done_due,
            active_due,
            fold_due,
            piggy_done: piggy(inv.completed_tokens, suffix_done),
            piggy_active: piggy(both, suffix_active),
        })
    }

    fn urgent_choice(&self, inv: &Inventory, e: &Economics, needed: f64) -> Choice {
        let k = e.best_k;
        let summaries = inv.summary_count >= 2;
        if e.net_done >= needed {
            return Choice::work(Decision::Urgent, 0, false);
        }
        if e.net_both >= needed {
            return Choice::work(Decision::Urgent, k, false);
        }
        if e.net_both > 0. && summaries && e.net_both + e.mixed_net >= needed {
            return Choice::work(Decision::Urgent, k, true);
        }
        // 先尝试合并摘要，再按需放宽尾部保护，最后一步永远保留。
        let active = &inv.active_work_nodes;
        let mut end = k;
        let mut gross = inv.completed_tokens + tokens(&active[..k]);
        while end + 1 < active.len() && gross - self.est.expected_summary_out(gross) < needed {
            gross += active[end].tokens as f64;
            end += 1;
        }
        let emergency = (gross - self.est.expected_summary_out(gross)).max(0.);
        if summaries && e.net_fold >= needed && e.net_fold > emergency.max(e.net_both) {
            return Choice::fold();
        }
        if emergency > e.net_both {
            let mut choice = Choice::work(
                Decision::Urgent,
                end,
                emergency < needed && summaries && e.mixed_net > 0.,
            );
            choice.relaxed = true;
            return choice;
        }
        if e.net_both > 0. {
            return Choice::work(Decision::Urgent, k, summaries && e.mixed_net > 0.);
        }
        if summaries && e.net_fold > 0. {
            return Choice::fold();
        }
        Choice::default()
    }

    fn choose(
        &self,
        inv: &Inventory,
        e: &Economics,
        latest: f64,
        margin: f64,
        stats: StepStats,
    ) -> (Choice, bool, Option<Cooldown>) {
        let window = self.cfg.usable_window as f64;
        let headroom = window - latest;
        let trigger_step = USER_TURN_PADDING.max(round(stats.g_p90));
        let urgent = headroom <= margin
            && (self
                .last_urgent_headroom
                .is_none_or(|old| headroom <= old - trigger_step)
                || headroom <= stats.g_max + USER_TURN_PADDING);
        if urgent {
            let choice = self.urgent_choice(
                inv,
                e,
                stats
                    .g_p90
                    .max(latest - (window - margin) + USER_TURN_PADDING),
            );
            if choice.mode != Decision::None {
                return (choice, true, Some(Cooldown::Urgent(headroom)));
            }
        }
        if let Some(cliff) = self.cfg.cliff
            && cliff < self.cfg.usable_window
            && self.cfg.cliff_multiplier > 1.
        {
            let left = cliff as f64 - latest;
            if left <= margin
                && self
                    .last_cliff_headroom
                    .is_none_or(|old| left <= old - trigger_step)
            {
                let delta = latest * (self.cfg.cliff_multiplier - 1.);
                let pays = |net: f64, cost| {
                    let saved = net.min(cliff as f64 - (latest - net)).max(0.);
                    saved > 0. && saved / stats.g_mean.max(1.) * delta >= cost
                };
                let choice = if pays(e.net_done, e.fixed_done) {
                    Choice::work(Decision::Cliff, 0, false)
                } else if pays(e.net_both, e.active_cost) {
                    Choice::work(Decision::Cliff, e.best_k, false)
                } else if inv.summary_count >= 2 && pays(e.net_fold, e.fold_cost) {
                    Choice::fold()
                } else {
                    Choice::default()
                };
                if choice.mode != Decision::None {
                    return (choice, urgent, Some(Cooldown::Cliff(left)));
                }
            }
        }
        let choice = if e.done_due {
            Choice::work(Decision::Done, 0, e.piggy_done)
        } else if e.active_due {
            Choice::work(Decision::Active, e.best_k, e.piggy_active)
        } else if e.fold_due {
            Choice::fold()
        } else {
            Choice::default()
        };
        (choice, urgent, None)
    }

    // 计租与步长跟随请求。冷却、核销和解锁只跟随真正生成的通知。
    pub(crate) fn on_notice_rendered(
        &mut self,
        d: &DecisionOutput,
        grant: &crate::fold::FoldGrant,
    ) {
        match d.cooldown {
            Some(Cooldown::Urgent(left)) => self.last_urgent_headroom = Some(left),
            Some(Cooldown::Cliff(left)) => self.last_cliff_headroom = Some(left),
            None => (),
        }
        let shown: std::collections::HashSet<_> =
            grant.entries.iter().flatten().map(|g| &g.id).collect();
        let includes = |nodes: &[Node]| nodes.iter().any(|n| shown.contains(&n.id));
        if includes(&d.inventory.completed_nodes) {
            self.rent_done = 0.;
        }
        if includes(&d.inventory.active_work_nodes) {
            self.rent_active = 0.;
            self.active_split_unlocked = true;
        }
        if includes(&d.inventory.summary_nodes) {
            self.rent_summary = 0.;
            self.rent_mixed = 0.;
        }
        self.fold_only_latch = d.fold_only_authorized;
    }

    pub fn decide(&mut self, input: &DecisionInput) -> Result<DecisionOutput, &'static str> {
        self.evaluate(input, None)
    }
    /// 宿主的自定义租金函数只参与本次评估，恢复快照后仍由宿主提供。paper-v1 忽略它。
    pub fn decide_with_rent(
        &mut self,
        input: &DecisionInput,
        cost: RentCost<'_>,
    ) -> Result<DecisionOutput, &'static str> {
        self.evaluate(
            input,
            (self.settings.preset != Preset::PaperV1).then_some(cost),
        )
    }
    fn evaluate(
        &mut self,
        input: &DecisionInput,
        cost: Option<RentCost<'_>>,
    ) -> Result<DecisionOutput, &'static str> {
        let latest = input.latest_tokens as f64;
        let cap = self.cfg.read_hard_cap_tokens as f64;
        let inv = inventory_context(&input.nodes);
        // 成本回调失败时不消费冷却或推进步长。经济公式只读取与步长无关的估算量。
        let e = self.economics(&inv, latest, cost)?;
        self.just_compacted = false;
        self.est.observe_step(latest, cap);
        let margin = self
            .est
            .get_braking_margin(self.cfg.usable_window as f64, cap);
        let (choice, urgent, cooldown) =
            self.choose(&inv, &e, latest, margin, self.est.get_step_stats());
        let mode = choice.mode;
        let active = &inv.active_work_nodes;
        let tail = |end: usize| active.get(end).map(|n| n.id.clone());
        let work = !matches!(mode, Decision::None | Decision::Fold);
        let (removable, candidate_ids) = if work {
            let prefix = &active[..choice.end];
            let candidates = inv
                .completed_nodes
                .iter()
                .chain(prefix)
                .map(|node| node.id.clone())
                .collect();
            (inv.completed_tokens + tokens(prefix), candidates)
        } else if mode == Decision::Fold {
            (inv.summary_tokens, ids(&inv.summary_nodes))
        } else {
            (0., Vec::new())
        };
        let should_notify = !candidate_ids.is_empty() && removable > 0.;
        let candidate_ids = if should_notify { candidate_ids } else { vec![] };
        // 历史解锁只影响迟滞，不扩大这次决策的工作前缀。
        let end = if should_notify && work { choice.end } else { 0 };
        let protected = &active[end..];
        let protected_tail_start_id = tail(end);
        let fold_only_authorized =
            mode == Decision::Fold || (!should_notify && self.fold_only_latch);
        let authorized_work_ids = if fold_only_authorized {
            Vec::new()
        } else {
            inv.completed_nodes
                .iter()
                .chain(&active[..end])
                .map(|node| node.id.clone())
                .collect()
        };
        let authorized_summary_ids =
            if (fold_only_authorized || choice.piggyback) && inv.summary_count >= 2 {
                ids(&inv.summary_nodes)
            } else {
                vec![]
            };
        let allowed: std::collections::HashSet<_> = authorized_summary_ids
            .iter()
            .chain(&authorized_work_ids)
            .collect();
        let authorized_ids: Vec<_> = input
            .nodes
            .iter()
            .filter(|n| allowed.contains(&n.id))
            .map(|n| n.id.clone())
            .collect();
        let allowed_up_to_id = if should_notify {
            candidate_ids.last()
        } else {
            authorized_ids.last()
        }
        .cloned();
        let mut output = DecisionOutput {
            should_notify,
            mode: if should_notify { mode } else { Decision::None },
            urgent: should_notify && urgent,
            piggyback_fold: should_notify && choice.piggyback,
            emergency_tail_relaxed: choice.relaxed,
            tau_steps: fixed(self.est.get_tau(), 100.),
            braking_margin: margin,
            protected_count: protected.len(),
            protected_tokens: tokens(protected),
            active_older_tokens: tokens(&active[..end]),
            inventory: inv,
            removable_tokens: if should_notify { removable } else { 0. },
            candidate_ids,
            authorized_ids,
            authorized_work_ids,
            authorized_summary_ids,
            fold_only_authorized,
            cooldown,
            allowed_up_to_id,
            protected_tail_start_id,
            notice: String::new(),
        };
        output.notice = render_decision_notice(&output);
        Ok(output)
    }
}
