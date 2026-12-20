//! Budget compact — an independently installable ContextPolicy plugin.
//!
//! Follows Codex `a3d93e1` `compact_token_budget.rs`: no summary model call;
//! start a new context window that keeps the system prefix, every unfinished
//! call unit and a recent tail of whole units, and replaces the rest with
//! pointers the history tools resolve by seq/event id. Raw events are untouched.
use std::borrow::Cow;
use std::sync::Arc;

use cordis_core::{Context, InjectSpec, Plugin, PreparedChange, Service};
use shenko_context_policy::{
    Availability, CONTRACT_VERSION, ContextInput, ContextPolicy, CostReport, HistoryItem,
    ItemKind, ModelCaps, PolicyError, PolicyManifest, PolicyRegistry, PreparedWindow, TriggerInput,
    WindowEntry, estimate_tokens, install_on, unit_is_unfinished, units,
    unknown_call_pointer_suffix, unresolved_calls,
};

pub const POLICY_ID: &str = "budget-compact";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetConfig {
    /// Compact once used tokens exceed this share of the model context.
    pub trigger_ratio: f32,
    /// Share of the model context the verbatim recent tail may use.
    pub recent_ratio: f32,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self { trigger_ratio: 0.85, recent_ratio: 0.3 }
    }
}

#[derive(Debug, Clone)]
pub struct BudgetCompact {
    config: BudgetConfig,
}

impl BudgetCompact {
    pub fn new(config: BudgetConfig) -> Self {
        Self { config }
    }

    /// The default configuration document of this strategy.
    pub fn default_config() -> serde_json::Value {
        let config = BudgetConfig::default();
        serde_json::json!({
            "trigger_ratio": config.trigger_ratio,
            "recent_ratio": config.recent_ratio,
        })
    }

    /// Read a configuration document. A malformed field is an error, never a
    /// silently ignored default.
    pub fn config_from_json(value: &serde_json::Value) -> Result<BudgetConfig, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "budget compact configuration must be an object".to_string())?;
        let default = BudgetConfig::default();
        let ratio = |key: &str, fallback: f32| -> Result<f32, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_f64()
                    .map(|number| number as f32)
                    .ok_or_else(|| format!("budget compact {key} must be a number")),
            }
        };
        let config = BudgetConfig {
            trigger_ratio: ratio("trigger_ratio", default.trigger_ratio)?,
            recent_ratio: ratio("recent_ratio", default.recent_ratio)?,
        };
        let valid = |value: f32| value > 0.0 && value <= 1.0;
        if !valid(config.trigger_ratio) || !valid(config.recent_ratio) {
            return Err("budget compact ratios must be in (0, 1]".into());
        }
        Ok(config)
    }
}

fn pointer(slice: &[HistoryItem]) -> WindowEntry {
    let from = slice.first().map_or(0, |item| item.at.seq);
    let to = slice.last().map_or(from, |item| item.at.seq);
    let note = match unknown_call_pointer_suffix(slice) {
        Some(suffix) => format!(
            "[history seq {from}..={to} is outside this window{suffix}; raw events stay readable by seq or event id through the history tools]"
        ),
        None => format!(
            "[history seq {from}..={to} is outside this window; raw events stay readable by seq or event id through the history tools]"
        ),
    };
    let tokens = estimate_tokens(&note);
    WindowEntry::Pointer { from, to, note, tokens }
}

impl ContextPolicy for BudgetCompact {
    fn manifest(&self) -> PolicyManifest {
        PolicyManifest {
            id: POLICY_ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract: CONTRACT_VERSION,
            requires: Vec::new(),
            provides: vec!["context.budget-window".into()],
            summary: "Starts a new context window that keeps the system prefix, every unfinished call unit and a recent tail of whole units, and points at the rest.".into(),
            dependencies: Vec::new(),
        }
    }

    fn availability(&self, _caps: &ModelCaps) -> Availability {
        Availability::Available
    }

    fn should_compact(&self, trigger: &TriggerInput<'_>) -> bool {
        trigger.used_tokens as f32 > trigger.caps.max_context as f32 * self.config.trigger_ratio
    }

    fn prepare(&self, input: &ContextInput<'_>) -> Result<PreparedWindow, PolicyError> {
        let items = input.items;
        let units = units(items);
        let unresolved = unresolved_calls(items);
        let system_units = units
            .iter()
            .take_while(|u| items[u.start..u.end].iter().all(|i| i.kind == ItemKind::System))
            .count();

        // 先为系统、未完成调用及每段历史指针留位。近期单元只使用剩余空间。
        let mandatory: Vec<bool> = units.iter().enumerate().map(|(i, range)| {
            i < system_units || unit_is_unfinished(&items[range.clone()], &unresolved)
        }).collect();
        let mut mandatory_cost = 0_u32;
        let mut at = 0;
        while at < units.len() {
            if mandatory[at] {
                for item in &items[units[at].clone()] {
                    mandatory_cost = mandatory_cost.saturating_add(item.tokens);
                }
                at += 1;
            } else {
                let start = units[at].start;
                while at < units.len() && !mandatory[at] { at += 1; }
                let end = units[at - 1].end;
                mandatory_cost = mandatory_cost.saturating_add(pointer(&items[start..end]).tokens());
            }
        }
        let tail_budget = ((input.caps.max_context as f32 * self.config.recent_ratio) as u32)
            .min(input.caps.max_context.saturating_sub(mandatory_cost));
        let mut tail_start = units.len();
        let mut tail_tokens = 0u32;
        while tail_start > system_units {
            let index = tail_start - 1;
            let unit_cost = if mandatory[index] { 0 } else {
                items[units[index].clone()].iter().fold(0_u32, |used, item| used.saturating_add(item.tokens))
            };
            if tail_tokens.saturating_add(unit_cost) > tail_budget { break; }
            tail_tokens = tail_tokens.saturating_add(unit_cost);
            tail_start = index;
        }

        let verbatim = |entries: &mut Vec<WindowEntry>, range: std::ops::Range<usize>| {
            entries.extend(
                items[range].iter().map(|i| WindowEntry::Verbatim { at: i.at, tokens: i.tokens }),
            );
        };
        let mut entries = Vec::new();
        let mut dropped: Option<(usize, usize)> = None;
        for (index, unit) in units.iter().enumerate() {
            let keep = mandatory[index] || index >= tail_start;
            if keep {
                if let Some((start, end)) = dropped.take() {
                    entries.push(pointer(&items[start..end]));
                }
                verbatim(&mut entries, unit.clone());
            } else {
                dropped = Some(dropped.map_or((unit.start, unit.end), |(start, _)| (start, unit.end)));
            }
        }
        if let Some((start, end)) = dropped {
            entries.push(pointer(&items[start..end]));
        }
        if !entries.iter().any(|e| matches!(e, WindowEntry::Pointer { .. })) {
            return Err(PolicyError::NoReduction);
        }

        let mut carried_calls: Vec<String> = unresolved.into_iter().collect();
        carried_calls.sort();
        let cost = CostReport {
            source_tokens: items.iter().map(|i| i.tokens).sum(),
            window_tokens: entries.iter().map(WindowEntry::tokens).sum(),
            ..CostReport::default()
        };
        Ok(PreparedWindow {
            base: input.base,
            policy: self.manifest(),
            entries,
            carried_calls,
            derivatives: Vec::new(),
            cost,
        })
    }
}

/// A config that passed [`BudgetCompactPlugin`]'s `prepare`. It is the
/// plugin's only Cordis Input, so a same-Fiber update cannot skip validation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ValidBudgetConfig(BudgetConfig);

impl ValidBudgetConfig {
    pub fn config(&self) -> BudgetConfig {
        self.0
    }
}

/// The installable plugin. Updating its config is a Cordis update of this
/// Fiber only; disposing it uninstalls budget compact and nothing else.
pub struct BudgetCompactPlugin;

impl BudgetCompactPlugin {
    /// Validate `config` and seal it as an in-place update for this plugin's
    /// Fiber (`FiberHandle::update`). The new generation installs a new
    /// epoch; windows prepared by the old one can no longer commit.
    pub fn update(config: BudgetConfig) -> Result<PreparedChange, std::io::Error> {
        Ok(PreparedChange::from_input::<Self>(Self.prepare(config)?))
    }
}

impl Plugin for BudgetCompactPlugin {
    type Config = BudgetConfig;
    type Input = ValidBudgetConfig;
    type PrepareError = std::io::Error;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(POLICY_ID)
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(PolicyRegistry::NAME)
    }

    fn prepare(&self, config: BudgetConfig) -> Result<ValidBudgetConfig, std::io::Error> {
        let valid = |r: f32| r > 0.0 && r <= 1.0;
        if !valid(config.trigger_ratio) || !valid(config.recent_ratio) {
            return Err(std::io::Error::other("budget compact ratios must be in (0, 1]"));
        }
        Ok(ValidBudgetConfig(config))
    }

    async fn apply(&self, ctx: Context, input: &ValidBudgetConfig) -> Result<(), std::io::Error> {
        install_on(&ctx, Arc::new(BudgetCompact::new(input.0)))?;
        Ok(())
    }
}
