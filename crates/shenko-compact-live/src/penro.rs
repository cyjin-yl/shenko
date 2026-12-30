// SPDX-License-Identifier: MIT OR Apache-2.0
//! `penro-compact`：把 `shenko-penro-policy` 的成本决策、最小授权与折叠计划校验
//! 接到 Shenko 的 `ContextPolicy` 合同上。
//!
//! 每次从本轮原始事件生成临时授权。窗口被账本采纳后才核销整批反馈，
//! 取消、重试和过期候选不改变下一次准备的估算基线。

use crate::card::HEADER;
use cordis_core::{Context, InjectSpec, Plugin, Service};
use serde::{Deserialize, Serialize};
use shenko_context_policy::{
    Availability, CONTRACT_VERSION, CallStatus, CommittedWindow, ContextInput, ContextPolicy,
    CostReport, HistoryItem, ItemKind, ModelCaps, PolicyError, PolicyManifest, PolicyRegistry,
    PreparedWindow, TriggerInput, WindowBase, WindowEntry, estimate_tokens, install_on, units,
    unresolved_calls,
};
use shenko_penro_policy::{
    DecisionInput, Node, NodeKind, PolicyConfig, PolicyController, ValidatedFold,
    fold::{FoldChange, FoldGroup, FoldValidationInput, minimum_saving, validate_fold_changes},
    notice::{NoticeOptions, render_fold_notice},
    presets::{PolicyOptions, Preset},
    structure_view,
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    ops::Range,
    sync::{Arc, Mutex, PoisonError},
};

pub const POLICY_ID: &str = "penro-compact";

// 不把整个历史重排为 JSON 树。只对小型工具回执做可逆的结构化预览。
const VIEW_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct PenroCompactConfig {
    /// 触发比例：已用 token 超过窗口的这个比例才准备新窗口。
    pub trigger_ratio: f32,
    /// 额外保护最后一个用户轮之前的最近若干个可折叠单元。
    pub keep_recent_units: usize,
    /// 未缓存输入、缓存读取、输出的相对价格。
    pub rates: [f64; 3],
    pub cache_write_multiplier: f64,
    pub read_hard_cap_tokens: u64,
    pub preset: Preset,
    pub lambda: Option<f64>,
    pub conservatism: Option<f64>,
    /// 通知条目低于这个净节省门槛就不展示。
    pub min_checkpoint_tokens: u64,
    /// 折叠摘录的字符上限。
    pub digest_max_chars: usize,
}

impl Default for PenroCompactConfig {
    fn default() -> Self {
        let defaults = PolicyConfig::new(1);
        Self {
            trigger_ratio: 0.85,
            keep_recent_units: 0,
            rates: defaults.rates,
            cache_write_multiplier: defaults.cache_write_multiplier,
            read_hard_cap_tokens: defaults.read_hard_cap_tokens,
            preset: Preset::default(),
            lambda: None,
            conservatism: None,
            min_checkpoint_tokens: 0,
            digest_max_chars: 1200,
        }
    }
}

impl PenroCompactConfig {
    fn policy_config(&self, usable_window: u64) -> PolicyConfig {
        PolicyConfig {
            usable_window,
            rates: self.rates,
            cache_write_multiplier: self.cache_write_multiplier,
            read_hard_cap_tokens: self.read_hard_cap_tokens,
            options: PolicyOptions {
                preset: self.preset,
                lambda: self.lambda,
                conservatism: self.conservatism,
                ..PolicyOptions::default()
            },
            ..PolicyConfig::new(usable_window)
        }
    }
}

// 只有同一策略安装、模型和来源窗口的反馈可以继承。授权本身从不缓存。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CommittedFold {
    from: u64,
    to: u64,
    item_count: usize,
    raw_tokens: u32,
    text: String,
    tokens: u32,
}

#[derive(Debug, Clone)]
struct Session {
    base: WindowBase,
    last_user: u64,
    controller: PolicyController,
    committed_folds: Vec<CommittedFold>,
}

#[derive(Debug)]
struct Pending {
    session: Session,
    batch: ValidatedFold,
    folds: Vec<(usize, CommittedFold)>,
}

#[derive(Debug, Clone)]
struct ObservedStep {
    base: WindowBase,
    last_user: u64,
    before: PolicyController,
    after: PolicyController,
}

#[derive(Debug, Default)]
struct PenroState {
    committed: Option<Session>,
    observed: Option<ObservedStep>,
    pending: Option<Pending>,
}

fn same_lineage(a: WindowBase, b: WindowBase) -> bool {
    a.source_window == b.source_window
        && a.model_generation == b.model_generation
        && a.policy_epoch == b.policy_epoch
}

#[derive(Debug, Clone, Default)]
pub struct PenroCompactPolicy {
    config: PenroCompactConfig,
    state: Arc<Mutex<PenroState>>,
}

impl PenroCompactPolicy {
    pub fn config_from_json(value: &serde_json::Value) -> Result<PenroCompactConfig, String> {
        if !value.is_object() {
            return Err("penro-compact 配置必须为对象".into());
        }
        let config = serde_json::from_value(value.clone()).map_err(|err| err.to_string())?;
        Ok(Self::new(config)?.config)
    }

    pub fn new(config: PenroCompactConfig) -> Result<Self, String> {
        if !(config.trigger_ratio > 0. && config.trigger_ratio <= 1.) {
            return Err("trigger_ratio 必须在 (0, 1] 内".into());
        }
        if !(256..=32_000).contains(&config.digest_max_chars) {
            return Err("digest_max_chars 必须在 [256, 32000] 内".into());
        }
        if config.preset == Preset::PaperV1
            && (config.lambda.is_some() || config.conservatism.is_some())
        {
            return Err("paper-v1 使用固定系数，不接受 lambda 或 conservatism".into());
        }
        // 控制器构造会校验价格、倍率、预设与保守系数；窗口大小在准备时才知道。
        PolicyController::new(config.policy_config(1)).map_err(str::to_owned)?;
        Ok(Self {
            config,
            state: Arc::new(Mutex::new(PenroState::default())),
        })
    }

    fn session(
        &self,
        input: &ContextInput<'_>,
        last_user: u64,
    ) -> Result<(Session, PolicyController), PolicyError> {
        let config = self.config.policy_config(u64::from(input.caps.max_context));
        let base = input.base;
        let (committed, observed) = {
            let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (state.committed.clone(), state.observed.clone())
        };
        let committed_folds = committed
            .as_ref()
            .filter(|old| same_lineage(old.base, base))
            .map(|old| old.committed_folds.clone())
            .unwrap_or_default();
        let controller = if let Some(obs) =
            observed.as_ref().filter(|obs| obs.base == base && obs.last_user == last_user)
        {
            let mut controller = obs.before.clone();
            controller
                .update_config(config)
                .map_err(|e| PolicyError::Other(e.into()))?;
            controller
        } else if let Some(obs) = observed
            .filter(|obs| same_lineage(obs.base, base) && obs.base.leaf_seq < base.leaf_seq)
        {
            let mut controller = obs.after;
            controller
                .update_config(config)
                .map_err(|e| PolicyError::Other(e.into()))?;
            if obs.last_user != last_user {
                controller.on_user_turn();
            }
            controller
        } else if let Some(old) = committed.filter(|old| same_lineage(old.base, base)) {
            let mut controller = old.controller;
            controller
                .update_config(config)
                .map_err(|e| PolicyError::Other(e.into()))?;
            if old.last_user != last_user {
                controller.on_user_turn();
            }
            controller
        } else {
            PolicyController::new(config).map_err(|e| PolicyError::Other(e.into()))?
        };
        let before = controller.clone();
        Ok((
            Session {
                base,
                last_user,
                controller,
                committed_folds,
            },
            before,
        ))
    }

    fn record_observed(
        &self,
        base: WindowBase,
        last_user: u64,
        before: PolicyController,
        after: PolicyController,
    ) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.observed = Some(ObservedStep {
            base,
            last_user,
            before,
            after,
        });
    }
}

/// 当前 surface：按顺序排列的组、原始序号与工具调用配平标记。
struct Surface {
    groups: Vec<FoldGroup>,
    ranges: Vec<Range<usize>>,
    carried: Vec<(Range<usize>, CommittedFold)>,
    surface_seqs: Vec<u64>,
    balanced_before: Vec<bool>,
    balanced_after: Vec<bool>,
}

// 文字没有授权效力，带检查点标记的系统项也不能据此变成可改写的摘要。
// 任何用户消息（包括穿插在调用与回执之间的消息）都保留原文。
fn foldable(item: &HistoryItem) -> bool {
    if !item.readable_in_full || !item.images.is_empty() {
        return false;
    }
    match &item.kind {
        ItemKind::Assistant { cancelled: false } => true,
        ItemKind::ToolCall {
            call_id,
            tool,
            status: CallStatus::Executed { ok: true },
            ..
        } => {
            !call_id.is_empty()
                && call_id.len() + tool.len() <= 1024
                && crate::ingress::eligible_tool(item).is_some()
        }
        ItemKind::ToolResult {
            status: CallStatus::Executed { ok: true },
            ..
        } => item
            .native_tool
            .as_ref()
            .is_none_or(|fact| fact.is_error == Some(false)),
        _ => false,
    }
}

fn recover_prior_folds(items: &[HistoryItem], prior_entries: &[WindowEntry]) -> Vec<CommittedFold> {
    let mut recovered = Vec::new();
    for entry in prior_entries {
        let WindowEntry::Text {
            from,
            to,
            text,
            tokens,
        } = entry
        else {
            continue;
        };
        if !text.starts_with(HEADER) || estimate_tokens(text) != *tokens {
            continue;
        }
        let Ok(start) = items.binary_search_by_key(from, |item| item.at.seq) else {
            return Vec::new();
        };
        let Ok(end_incl) = items.binary_search_by_key(to, |item| item.at.seq) else {
            return Vec::new();
        };
        let end = end_incl + 1;
        if start >= end {
            return Vec::new();
        }
        let Some(raw_tokens) = items[start..end]
            .iter()
            .try_fold(0u32, |sum, item| sum.checked_add(item.tokens))
        else {
            return Vec::new();
        };
        recovered.push(CommittedFold {
            from: *from,
            to: *to,
            item_count: end - start,
            raw_tokens,
            text: text.clone(),
            tokens: *tokens,
        });
    }
    recovered
}

fn resolve_committed_folds(
    items: &[HistoryItem],
    unit_ranges: &[Range<usize>],
    balanced_before: &[bool],
    balanced_after: &[bool],
    last_user: usize,
    folds: &[CommittedFold],
) -> Vec<(Range<usize>, CommittedFold)> {
    if folds.is_empty() {
        return Vec::new();
    }
    let unit_starts: HashSet<usize> = unit_ranges.iter().map(|r| r.start).collect();
    let unit_ends: HashSet<usize> = unit_ranges.iter().map(|r| r.end).collect();
    let mut carried = Vec::with_capacity(folds.len());
    let mut prev_end = 0;
    for fold in folds {
        let Ok(start) = items.binary_search_by_key(&fold.from, |item| item.at.seq) else {
            return Vec::new();
        };
        let Ok(end_incl) = items.binary_search_by_key(&fold.to, |item| item.at.seq) else {
            return Vec::new();
        };
        let end = end_incl + 1;
        if start < prev_end
            || start >= end
            || end > last_user
            || end - start != fold.item_count
            || !unit_starts.contains(&start)
            || !unit_ends.contains(&end)
            || !balanced_before[start]
            || !balanced_after[end_incl]
            || !items[start..end].iter().all(foldable)
        {
            return Vec::new();
        }
        let raw_tokens = items[start..end]
            .iter()
            .try_fold(0u32, |sum, item| sum.checked_add(item.tokens));
        if raw_tokens != Some(fold.raw_tokens) {
            return Vec::new();
        }
        carried.push((start..end, fold.clone()));
        prev_end = end;
    }
    carried
}

impl Surface {
    fn build(
        items: &[HistoryItem],
        committed_folds: &[CommittedFold],
        config: &PenroCompactConfig,
        input: &ContextInput<'_>,
    ) -> Result<Self, PolicyError> {
        let mut open = HashMap::new();
        let mut seen = HashSet::new();
        let mut balanced_before = Vec::with_capacity(items.len());
        let mut balanced_after = Vec::with_capacity(items.len());
        for item in items {
            input.check_cancelled()?;
            balanced_before.push(open.is_empty());
            match &item.kind {
                ItemKind::ToolCall { call_id, .. } => {
                    if !seen.insert(call_id) {
                        return Err(PolicyError::NoReduction);
                    }
                    open.insert(call_id, item.native_tool.as_ref().map(|fact| fact.exchange));
                }
                ItemKind::ToolResult { call_id, .. } => {
                    let expected = item.native_tool.as_ref().map(|fact| fact.exchange);
                    if open.remove(call_id) != Some(expected) {
                        return Err(PolicyError::NoReduction);
                    }
                }
                _ => {}
            }
            balanced_after.push(open.is_empty());
        }
        let unit_ranges = units(items);
        let last_user = items
            .iter()
            .rposition(|item| matches!(item.kind, ItemKind::User))
            .ok_or(PolicyError::NoReduction)?;
        let carried = resolve_committed_folds(
            items,
            &unit_ranges,
            &balanced_before,
            &balanced_after,
            last_user,
            committed_folds,
        );
        let mut groups = Vec::with_capacity(unit_ranges.len());
        let mut ranges = Vec::with_capacity(unit_ranges.len());
        let mut u = 0;
        let mut c = 0;
        while u < unit_ranges.len() {
            input.check_cancelled()?;
            if let Some((carried_range, fold)) = carried.get(c)
                && unit_ranges[u].start == carried_range.start
            {
                while u < unit_ranges.len() && unit_ranges[u].end <= carried_range.end {
                    u += 1;
                }
                let idx = groups.len();
                groups.push(FoldGroup {
                    node: Node {
                        id: format!("c{idx:06}"),
                        kind: NodeKind::Other,
                        tokens: u64::from(fold.tokens),
                        complete: false,
                    },
                    seqs: items[carried_range.clone()]
                        .iter()
                        .map(|item| item.at.seq)
                        .collect(),
                    title: String::new(),
                });
                ranges.push(carried_range.clone());
                c += 1;
                continue;
            }
            let range = unit_ranges[u].clone();
            u += 1;
            let slice = &items[range.clone()];
            let kind = if slice.iter().any(|item| matches!(item.kind, ItemKind::User)) {
                NodeKind::User
            } else if slice.iter().all(foldable) {
                NodeKind::Work
            } else {
                NodeKind::Other
            };
            let idx = groups.len();
            groups.push(FoldGroup {
                node: Node {
                    id: format!("r{idx:06}"),
                    kind,
                    tokens: slice.iter().map(|item| u64::from(item.tokens)).sum(),
                    complete: kind == NodeKind::Work
                        && range.end <= last_user
                        && balanced_before[range.start]
                        && balanced_after[range.end - 1],
                },
                seqs: slice.iter().map(|item| item.at.seq).collect(),
                // 通知只用于取得最小授权，不需要复制历史正文。
                title: String::new(),
            });
            ranges.push(range);
        }
        for group in groups
            .iter_mut()
            .rev()
            .filter(|g| g.node.complete)
            .take(config.keep_recent_units)
        {
            group.node.complete = false;
        }
        Ok(Self {
            groups,
            ranges,
            carried,
            surface_seqs: items.iter().map(|item| item.at.seq).collect(),
            balanced_before,
            balanced_after,
        })
    }

    fn group_index(&self, id: &str) -> Option<usize> {
        self.groups.iter().position(|group| group.node.id == id)
    }
}

// 原始事件仍是回读权威。仅对限长的结构化正文生成可逆视图，
// 布局元数据及续行编码不充当原始证据。
fn tool_result_body(text: &str) -> Cow<'_, str> {
    const MAX_ENVELOPE_BYTES: usize = 2 * 1024 * 1024;
    if text.len() <= MAX_ENVELOPE_BYTES
        && text.trim_start().starts_with('{')
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
        && let Some(inner) = value
            .get("result")
            .and_then(|r| {
                r.get("observation")
                    .and_then(|o| o.get("text"))
                    .or_else(|| r.get("text"))
            })
            .and_then(serde_json::Value::as_str)
    {
        return Cow::Owned(inner.to_owned());
    }
    Cow::Borrowed(text)
}

fn excerpt(text: &str) -> String {
    let view = (text.len() <= VIEW_BYTES && text.trim_start().starts_with(['{', '[']))
        .then(|| structure_view::readable(text).ok())
        .flatten();
    let line = view
        .as_deref()
        .unwrap_or(text)
        .lines()
        .map(str::trim)
        .find(|s| !s.is_empty() && !s.starts_with("@@") && !matches!(*s, "{" | "[" | "}" | "]"))
        .unwrap_or_default();
    match line.char_indices().nth(240) {
        Some((at, _)) => format!("{}…", &line[..at]),
        None => line.to_owned(),
    }
}

fn digest(
    input: &ContextInput<'_>,
    range: Range<usize>,
    limit: usize,
) -> Result<String, PolicyError> {
    let slice = &input.items[range];
    let from = slice[0].at.seq;
    let to = slice[slice.len() - 1].at.seq;
    if to - from != slice.len() as u64 - 1 {
        return Err(PolicyError::NoReduction);
    }
    let mut text = format!(
        "{HEADER}\n[penro-compact:pointer history.query seq {from}..={to}] 共 {} 条原始事件，可按序号回读。",
        slice.len()
    );
    let mut remaining = limit.saturating_sub(text.encode_utf16().count());
    for item in slice {
        input.check_cancelled()?;
        let seq = item.at.seq;
        let line = match &item.kind {
            ItemKind::Assistant { cancelled: false } => {
                format!("[assistant] #{seq} {}", excerpt(&item.text))
            }
            ItemKind::ToolCall { call_id, tool, .. } => {
                format!("[tool_call] #{seq} {tool:?} id={call_id:?}")
            }
            ItemKind::ToolResult { call_id, status } => format!(
                "[tool_result] #{seq} id={call_id:?} 状态={status:?}\n[tool] {}",
                excerpt(&tool_result_body(&item.text))
            ),
            _ => return Err(PolicyError::NoReduction),
        };
        let Some(left) = remaining.checked_sub(line.encode_utf16().count() + 1) else {
            break;
        };
        remaining = left;
        text.push('\n');
        text.push_str(&line);
    }
    Ok(text.trim_end().into())
}

impl ContextPolicy for PenroCompactPolicy {
    fn manifest(&self) -> PolicyManifest {
        PolicyManifest {
            id: POLICY_ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract: CONTRACT_VERSION,
            provides: vec!["context.penro-compact".into()],
            summary: "按 Penro 成本决策折叠已完成的旧工作，保留系统前缀、未完成调用与最近用户轮，折叠计划先整体校验再提交。"
                .into(),
            ..PolicyManifest::default()
        }
    }

    fn availability(&self, _: &ModelCaps) -> Availability {
        Availability::Available
    }

    fn should_compact(&self, trigger: &TriggerInput<'_>) -> bool {
        // f32 在大窗口上无法区分相邻整数，比较用 f64 精确进行。
        f64::from(trigger.used_tokens)
            > f64::from(trigger.caps.max_context) * f64::from(self.config.trigger_ratio)
    }

    fn prepare(&self, input: &ContextInput<'_>) -> Result<PreparedWindow, PolicyError> {
        let items = input.items;
        if items.is_empty() {
            return Err(PolicyError::NoReduction);
        }
        let mut source_tokens = 0u32;
        let mut previous = None;
        for item in items {
            input.check_cancelled()?;
            if previous.is_some_and(|seq| seq >= item.at.seq) {
                return Err(PolicyError::NoReduction);
            }
            previous = Some(item.at.seq);
            source_tokens = source_tokens
                .checked_add(item.tokens)
                .ok_or(PolicyError::NoReduction)?;
        }
        let last_user = items
            .iter()
            .rfind(|item| matches!(item.kind, ItemKind::User))
            .ok_or(PolicyError::NoReduction)?
            .at
            .seq;
        let (mut session, before_decide) = self.session(input, last_user)?;
        let recovered_folds = if !input.prior_entries.is_empty() {
            recover_prior_folds(items, input.prior_entries)
        } else {
            session.committed_folds.clone()
        };
        let surface = Surface::build(items, &recovered_folds, &self.config, input)?;
        let mut effective_source_tokens = source_tokens;
        for (range, fold) in &surface.carried {
            let raw_span = items[range.clone()]
                .iter()
                .try_fold(0u32, |sum, item| sum.checked_add(item.tokens))
                .ok_or(PolicyError::NoReduction)?;
            effective_source_tokens = effective_source_tokens
                .checked_sub(raw_span)
                .and_then(|v| v.checked_add(fold.tokens))
                .ok_or(PolicyError::NoReduction)?;
        }
        let pressure = u64::from(input.used_tokens);
        input.check_cancelled()?;
        let decision = session
            .controller
            .decide(&DecisionInput {
                nodes: surface.groups.iter().map(|g| g.node.clone()).collect(),
                latest_tokens: pressure,
            })
            .map_err(|e| PolicyError::Other(e.into()))?;
        let after_decide = session.controller.clone();
        if !decision.should_notify {
            input.check_cancelled()?;
            self.record_observed(input.base, last_user, before_decide, after_decide);
            return Err(PolicyError::NoReduction);
        }
        let allowed: HashSet<&str> = decision.authorized_ids.iter().map(String::as_str).collect();
        let eligible = |g: &FoldGroup| {
            g.node.complete
                && allowed.contains(g.node.id.as_str())
                && (g.node.kind == NodeKind::Summary
                    || (!decision.fold_only_authorized && g.node.kind == NodeKind::Work))
        };
        let mut excluded_ids = HashSet::new();
        let mut precomputed: HashMap<(String, String), (String, u64)> = HashMap::new();
        for chunk in surface
            .groups
            .chunk_by(|a, b| eligible(a) && eligible(b) && a.node.kind == b.node.kind)
            .filter(|chunk| eligible(&chunk[0]))
        {
            input.check_cancelled()?;
            let first = &chunk[0].node;
            let last = &chunk[chunk.len() - 1].node;
            let Some(start) = surface.group_index(&first.id) else {
                continue;
            };
            let Some(end) = surface.group_index(&last.id) else {
                continue;
            };
            let range = surface.ranges[start].start..surface.ranges[end].end;
            let removed = chunk
                .iter()
                .fold(0u64, |sum, g| sum.saturating_add(g.node.tokens));
            match digest(input, range, self.config.digest_max_chars) {
                Ok(text) => {
                    let retained = u64::from(estimate_tokens(&text));
                    if removed.saturating_sub(retained) >= minimum_saving(removed) {
                        precomputed.insert((first.id.clone(), last.id.clone()), (text, retained));
                    } else {
                        excluded_ids.extend(chunk.iter().map(|g| g.node.id.clone()));
                    }
                }
                Err(PolicyError::NoReduction) => {
                    excluded_ids.extend(chunk.iter().map(|g| g.node.id.clone()));
                }
                Err(err) => return Err(err),
            }
        }
        let filtered_groups: Vec<FoldGroup> = surface
            .groups
            .iter()
            .cloned()
            .map(|mut g| {
                if excluded_ids.contains(&g.node.id) {
                    g.node.complete = false;
                }
                g
            })
            .collect();
        let options = NoticeOptions {
            usable_window: session.controller.config().usable_window,
            pressure,
            min_checkpoint_tokens: self.config.min_checkpoint_tokens,
            preset: self.config.preset,
            fidelity_contract: true,
            ptc_only: false,
        };
        // 上游通知提及的交互工具没有安装。只用实际有净节省的有界条目生成内部折叠计划。
        let Some(notice) = render_fold_notice(
            &mut session.controller,
            &decision,
            &filtered_groups,
            &options,
            |text| estimate_tokens(text) as usize,
        ) else {
            input.check_cancelled()?;
            self.record_observed(input.base, last_user, before_decide, after_decide);
            return Err(PolicyError::NoReduction);
        };
        let grant = notice.grant;
        input.check_cancelled()?;
        let mut changes = Vec::with_capacity(grant.entries.len());
        let mut retained_tokens = Vec::with_capacity(grant.entries.len());
        for entry in &grant.entries {
            let first = entry.first().ok_or(PolicyError::NoReduction)?;
            let last = entry.last().ok_or(PolicyError::NoReduction)?;
            let start = surface
                .group_index(&first.id)
                .ok_or(PolicyError::NoReduction)?;
            let end = surface
                .group_index(&last.id)
                .ok_or(PolicyError::NoReduction)?;
            let (text, retained) =
                if let Some(hit) = precomputed.remove(&(first.id.clone(), last.id.clone())) {
                    hit
                } else {
                    let range = surface.ranges[start].start..surface.ranges[end].end;
                    let text = digest(input, range, self.config.digest_max_chars)?;
                    let retained = u64::from(estimate_tokens(&text));
                    (text, retained)
                };
            retained_tokens.push(retained);
            changes.push(FoldChange {
                start_id: first.id.clone(),
                end_id: (start != end).then(|| last.id.clone()),
                text: Some(text),
                override_summary: None,
                correction: None,
            });
        }
        input.check_cancelled()?;
        let Ok(batch) = validate_fold_changes(&FoldValidationInput {
            preset: self.config.preset,
            grant,
            changes,
            groups: surface.groups,
            surface_seqs: surface.surface_seqs,
            balanced_before: surface.balanced_before,
            balanced_after: surface.balanced_after,
            outer_seq: input.base.leaf_seq,
            retained_tokens,
            todo_updates: Vec::new(),
        }) else {
            input.check_cancelled()?;
            self.record_observed(input.base, last_user, before_decide, after_decide);
            return Err(PolicyError::NoReduction);
        };

        let mut all_folds = Vec::with_capacity(surface.carried.len() + batch.plans.len());
        all_folds.extend(surface.carried);
        for plan in &batch.plans {
            input.check_cancelled()?;
            let from = *plan.seqs.first().ok_or(PolicyError::NoReduction)?;
            let to = *plan.seqs.last().ok_or(PolicyError::NoReduction)?;
            let start = items
                .binary_search_by_key(&from, |item| item.at.seq)
                .map_err(|_| PolicyError::NoReduction)?;
            let end = start + plan.seqs.len();
            if end > items.len() || items[end - 1].at.seq != to {
                return Err(PolicyError::NoReduction);
            }
            let raw_tokens = items[start..end]
                .iter()
                .try_fold(0u32, |sum, item| sum.checked_add(item.tokens))
                .ok_or(PolicyError::NoReduction)?;
            let text = plan.text.clone().ok_or(PolicyError::NoReduction)?;
            let tokens = estimate_tokens(&text);
            all_folds.push((
                start..end,
                CommittedFold {
                    from,
                    to,
                    item_count: plan.seqs.len(),
                    raw_tokens,
                    text,
                    tokens,
                },
            ));
        }
        all_folds.sort_by_key(|(range, _)| range.start);
        let verbatim = |item: &HistoryItem| WindowEntry::Verbatim {
            at: item.at,
            tokens: item.tokens,
        };
        let mut entries = Vec::with_capacity(items.len());
        let mut folds = Vec::with_capacity(all_folds.len());
        let mut cursor = 0;
        for (range, fold) in all_folds {
            input.check_cancelled()?;
            if range.start < cursor {
                return Err(PolicyError::NoReduction);
            }
            entries.extend(items[cursor..range.start].iter().map(verbatim));
            folds.push((entries.len(), fold.clone()));
            entries.push(WindowEntry::Text {
                from: fold.from,
                to: fold.to,
                text: fold.text,
                tokens: fold.tokens,
            });
            cursor = range.end;
        }
        entries.extend(items[cursor..].iter().map(verbatim));
        let window_tokens = entries
            .iter()
            .try_fold(0u32, |sum, e| sum.checked_add(e.tokens()))
            .ok_or(PolicyError::NoReduction)?;
        if window_tokens >= effective_source_tokens || window_tokens >= source_tokens {
            input.check_cancelled()?;
            self.record_observed(input.base, last_user, before_decide, after_decide);
            return Err(PolicyError::NoReduction);
        }
        if window_tokens > input.reserved.max_context {
            return Err(PolicyError::OverBudget {
                window: window_tokens,
                limit: input.reserved.max_context,
            });
        }
        let mut carried_calls: Vec<_> = unresolved_calls(items).into_iter().collect();
        carried_calls.sort_unstable();
        let cost = CostReport {
            source_tokens,
            window_tokens,
            model_calls: 0,
            raw_events_covered: items.len() as u64,
            open_calls: carried_calls.len() as u32,
            ..CostReport::default()
        };
        input.check_cancelled()?;
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.observed = Some(ObservedStep {
                base: input.base,
                last_user,
                before: before_decide,
                after: after_decide,
            });
            state.pending = Some(Pending {
                session,
                batch,
                folds,
            });
        }
        Ok(PreparedWindow {
            base: input.base,
            policy: self.manifest(),
            entries,
            carried_calls,
            derivatives: vec![],
            cost,
        })
    }

    fn on_window_committed(&self, window: &CommittedWindow) {
        // 只检查上限为 MAX_FOLD_CHANGES 的派生条目。新候选可能已替换旧候选，
        // 不确定时放弃学习，不把不同的折叠结果记到同一个控制器上。
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(pending) = state.pending.as_ref() else {
            return;
        };
        if window.base != Some(pending.session.base)
            || window
                .entries
                .iter()
                .filter(|e| matches!(e, WindowEntry::Text { .. }))
                .count()
                != pending.folds.len()
            || !pending.folds.iter().all(|(i, fold)| {
                matches!(
                    window.entries.get(*i),
                    Some(WindowEntry::Text {
                        from,
                        to,
                        text,
                        tokens,
                    }) if *from == fold.from
                        && *to == fold.to
                        && text == &fold.text
                        && *tokens == fold.tokens
                )
            })
        {
            return;
        }
        if let Some(Pending {
            mut session,
            batch,
            folds,
        }) = state.pending.take()
        {
            session.controller.on_fold_committed(&batch);
            session.base.source_window = window.id;
            session.committed_folds = folds.into_iter().map(|(_, fold)| fold).collect();
            state.committed = Some(session);
            state.observed = None;
        }
    }
}

pub struct PenroCompactPlugin;

impl Plugin for PenroCompactPlugin {
    type Config = PenroCompactConfig;
    type Input = PenroCompactPolicy;
    type PrepareError = std::io::Error;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(POLICY_ID)
    }
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(PolicyRegistry::NAME)
    }
    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        PenroCompactPolicy::new(config).map_err(std::io::Error::other)
    }
    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        install_on(&ctx, Arc::new(input.clone()))?;
        Ok(())
    }
}

#[cfg(test)]
#[path = "penro_tests.rs"]
mod tests;
