// SPDX-License-Identifier: MIT OR Apache-2.0
use crate::{IngressEconomics, card, cut};
use cordis_core::{Context, InjectSpec, Plugin, Service};
use serde::{Deserialize, Serialize};
use shenko_context_policy::{
    Availability, CONTRACT_VERSION, ContextInput, ContextPolicy, CostReport, HistoryItem, ItemKind,
    ModelCaps, PolicyError, PolicyManifest, PolicyRegistry, PreparedWindow, TriggerInput,
    WindowEntry, install_on, unit_is_unfinished, units, unresolved_calls,
};
use std::{borrow::Cow, sync::Arc};

pub const POLICY_ID: &str = "live-compact";

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LiveCompactConfig {
    pub trigger_ratio: f32,
    pub keep_rounds: usize,
    pub min_tokens: u32,
    pub chunk_min: u32,
    pub chunk_max: u32,
    pub ingress: IngressEconomics,
}

impl Default for LiveCompactConfig {
    fn default() -> Self {
        Self {
            trigger_ratio: 0.85,
            keep_rounds: 3,
            min_tokens: 20_000,
            chunk_min: 1000,
            chunk_max: 32_000,
            ingress: IngressEconomics::default(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct LiveCompactPolicy {
    config: LiveCompactConfig,
}

impl LiveCompactPolicy {
    pub fn config_from_json(value: &serde_json::Value) -> Result<LiveCompactConfig, String> {
        if !value.is_object() {
            return Err("live-compact 配置必须为对象".into());
        }
        let config = serde_json::from_value(value.clone()).map_err(|err| err.to_string())?;
        Ok(Self::new(config)?.config)
    }

    pub fn new(config: LiveCompactConfig) -> Result<Self, String> {
        if !(config.trigger_ratio > 0. && config.trigger_ratio <= 1.) {
            return Err("trigger_ratio 必须在 (0, 1] 内".into());
        }
        if config.chunk_min == 0 || config.chunk_min > config.chunk_max {
            return Err("必须满足 0 < chunk_min <= chunk_max".into());
        }
        if !config.ingress.valid() {
            return Err("入站价格或回读先验无效".into());
        }
        Ok(Self { config })
    }
}

impl ContextPolicy for LiveCompactPolicy {
    fn manifest(&self) -> PolicyManifest {
        PolicyManifest {
            id: POLICY_ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract: CONTRACT_VERSION,
            provides: vec!["context.live-compact".into()],
            summary:
                "按完整工具轮预览或摘录旧证据，保留系统前缀、待处理调用和最近用户消息，支持原文回读。"
                    .into(),
            ..PolicyManifest::default()
        }
    }

    fn availability(&self, _: &ModelCaps) -> Availability {
        Availability::Available
    }

    fn should_compact(&self, trigger: &TriggerInput<'_>) -> bool {
        // f32 在大窗口上无法区分相邻整数，"一半加一"会漏触发；比较用 f64 精确进行。
        f64::from(trigger.used_tokens)
            > f64::from(trigger.caps.max_context) * f64::from(self.config.trigger_ratio)
    }

    fn prepare(&self, input: &ContextInput<'_>) -> Result<PreparedWindow, PolicyError> {
        let items = input.items;
        let mut source_tokens = 0u32;
        let mut previous = None;
        let mut has_pending = false;
        for item in items {
            input.check_cancelled()?;
            if previous.is_some_and(|seq| seq >= item.at.seq) {
                return Err(PolicyError::NoReduction);
            }
            previous = Some(item.at.seq);
            source_tokens = source_tokens
                .checked_add(item.tokens)
                .ok_or(PolicyError::NoReduction)?;
            has_pending |= matches!(item.kind, ItemKind::ToolCall { status, .. } | ItemKind::ToolResult { status, .. } if status.requires_verbatim());
        }
        if source_tokens < self.config.min_tokens {
            return Err(PolicyError::NoReduction);
        }
        let cut = cut::select(items, &self.config).ok_or(PolicyError::NoReduction)?;
        let slice = &items[cut.range.clone()];
        // 闭区间不能声称覆盖没读过的事件。原文单元只需检查候选区，排序上界为 256 项。
        if slice
            .windows(2)
            .any(|w| w[0].at.seq.checked_add(1) != Some(w[1].at.seq))
        {
            return Err(PolicyError::NoReduction);
        }
        // 没有 Pending 时无需为全部已完成调用再次建立多张散列表。
        let unresolved = if has_pending {
            unresolved_calls(items)
        } else {
            Default::default()
        };
        if units(slice)
            .into_iter()
            .any(|r| unit_is_unfinished(&slice[r], &unresolved))
        {
            return Err(PolicyError::NoReduction);
        }
        let replacement = card::build(input, &cut, &self.config).ok_or(PolicyError::NoReduction)?;
        let window_tokens = source_tokens - slice.iter().map(|item| item.tokens).sum::<u32>()
            + replacement.tokens();
        if window_tokens >= source_tokens {
            return Err(PolicyError::NoReduction);
        }
        if window_tokens > input.reserved.max_context {
            return Err(PolicyError::OverBudget {
                window: window_tokens,
                limit: input.reserved.max_context,
            });
        }
        let mut entries = Vec::with_capacity(items.len() - slice.len() + 1);
        let verbatim = |item: &HistoryItem| WindowEntry::Verbatim {
            at: item.at,
            tokens: item.tokens,
        };
        entries.extend(items[..cut.range.start].iter().map(verbatim));
        entries.push(replacement);
        entries.extend(items[cut.range.end..].iter().map(verbatim));
        let mut carried_calls: Vec<_> = unresolved.into_iter().collect();
        carried_calls.sort_unstable();
        // 只有 WindowLedger 提交时才知道前一个窗口的真实输入与模型代际。
        let cost = CostReport {
            source_tokens,
            window_tokens,
            model_calls: 0,
            raw_events_covered: items.len() as u64,
            open_calls: carried_calls.len() as u32,
            ..CostReport::default()
        };
        Ok(PreparedWindow {
            base: input.base,
            policy: self.manifest(),
            entries,
            carried_calls,
            derivatives: vec![],
            cost,
        })
    }
}

pub struct LiveCompactPlugin;

impl Plugin for LiveCompactPlugin {
    type Config = LiveCompactConfig;
    type Input = LiveCompactPolicy;
    type PrepareError = std::io::Error;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(POLICY_ID)
    }
    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(PolicyRegistry::NAME)
    }
    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        LiveCompactPolicy::new(config).map_err(std::io::Error::other)
    }
    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        install_on(&ctx, Arc::new(input.clone()))?;
        Ok(())
    }
}
