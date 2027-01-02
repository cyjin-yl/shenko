//! Budget compact — an independently installable ContextPolicy plugin.
//!
//! Follows Codex `a3d93e1` `compact_token_budget.rs`: no summary model call;
//! start a new context window that keeps the system prefix, every unfinished
//! call unit and a recent tail of whole units, and replaces the rest with
//! pointers the history tools resolve by seq/event id. Raw events are untouched.
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use cordis_core::{Context, InjectSpec, Plugin, PreparedChange, Service};
use shenko_context_policy::{
    Availability, CONTRACT_VERSION, ContextInput, ContextPolicy, CostReport, HandoffDigestConfig,
    HistoryItem, ItemKind, ModelCaps, PolicyError, PolicyManifest, PolicyRegistry, PreparedWindow,
    TriggerInput, WindowEntry, compaction_handoff_digest, estimate_tokens, install_on,
    unit_is_unfinished, units, unknown_call_pointer_suffix, unresolved_calls,
};

pub const POLICY_ID: &str = "budget-compact";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BudgetConfig {
    /// Compact once used tokens exceed this share of the model context.
    pub trigger_ratio: f32,
    /// Share of the model context the verbatim recent tail may use.
    pub recent_ratio: f32,
    /// Attach a bounded structural handoff digest (recent conversations,
    /// remember calls, and tool/task outcomes) to compacted pointer ranges.
    pub include_handoff_digest: bool,
    /// Character ceiling for one dropped range's handoff digest.
    pub handoff_digest_max_chars: usize,
    /// Distinct conversations outside the global recent tail that may retain
    /// per-conversation recent anchor units (0 disables anchor retention).
    pub anchor_conversations: usize,
    /// Maximum recent units retained per anchored conversation.
    pub anchor_units_per_conversation: usize,
    /// Share of the model context available for per-conversation anchor units.
    pub anchor_budget_ratio: f32,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            trigger_ratio: 0.85,
            recent_ratio: 0.3,
            include_handoff_digest: true,
            handoff_digest_max_chars: 2400,
            anchor_conversations: 4,
            anchor_units_per_conversation: 2,
            anchor_budget_ratio: 0.15,
        }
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
            "include_handoff_digest": config.include_handoff_digest,
            "handoff_digest_max_chars": config.handoff_digest_max_chars,
            "anchor_conversations": config.anchor_conversations,
            "anchor_units_per_conversation": config.anchor_units_per_conversation,
            "anchor_budget_ratio": config.anchor_budget_ratio,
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
        let boolean = |key: &str, fallback: bool| -> Result<bool, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| format!("budget compact {key} must be a boolean")),
            }
        };
        let bounded = |key: &str, fallback: usize, max: usize| -> Result<usize, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= max)
                    .ok_or_else(|| format!("budget compact {key} must be an integer in 0..={max}")),
            }
        };
        let config = BudgetConfig {
            trigger_ratio: ratio("trigger_ratio", default.trigger_ratio)?,
            recent_ratio: ratio("recent_ratio", default.recent_ratio)?,
            include_handoff_digest: boolean("include_handoff_digest", default.include_handoff_digest)?,
            handoff_digest_max_chars: bounded(
                "handoff_digest_max_chars",
                default.handoff_digest_max_chars,
                16_384,
            )?,
            anchor_conversations: bounded("anchor_conversations", default.anchor_conversations, 32)?,
            anchor_units_per_conversation: bounded(
                "anchor_units_per_conversation",
                default.anchor_units_per_conversation,
                16,
            )?,
            anchor_budget_ratio: ratio("anchor_budget_ratio", default.anchor_budget_ratio)?,
        };
        let valid = |value: f32| value > 0.0 && value <= 1.0;
        if !valid(config.trigger_ratio)
            || !valid(config.recent_ratio)
            || !(0.0..=0.5).contains(&config.anchor_budget_ratio)
        {
            return Err("budget compact ratios must be in range".into());
        }
        Ok(config)
    }
}

#[cfg(test)]
thread_local! {
    static PLAN_SEGMENTS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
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

fn pointer_with_digest(
    slice: &[HistoryItem],
    include_digest: bool,
    max_digest_chars: usize,
    max_digest_tokens: u32,
) -> WindowEntry {
    let base = pointer(slice);
    if !include_digest || max_digest_chars < 120 || max_digest_tokens < 40 {
        return base;
    }
    let WindowEntry::Pointer { from, to, note, tokens } = base else {
        unreachable!();
    };
    let char_cap = max_digest_chars.min((max_digest_tokens as usize).saturating_mul(2));
    let digest_cfg = HandoffDigestConfig {
        max_chars: char_cap,
        ..HandoffDigestConfig::default()
    };
    let Some(digest) = compaction_handoff_digest(slice, &digest_cfg) else {
        return WindowEntry::Pointer { from, to, note, tokens };
    };
    let candidate = format!("{note}\n{digest}");
    let candidate_tokens = estimate_tokens(&candidate);
    if candidate_tokens.saturating_sub(tokens) > max_digest_tokens {
        return WindowEntry::Pointer { from, to, note, tokens };
    }
    WindowEntry::Pointer {
        from,
        to,
        note: candidate,
        tokens: candidate_tokens,
    }
}

impl ContextPolicy for BudgetCompact {
    fn manifest(&self) -> PolicyManifest {
        PolicyManifest {
            id: POLICY_ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract: CONTRACT_VERSION,
            requires: Vec::new(),
            provides: vec!["context.budget-window".into()],
            summary: "Starts a new context window that keeps the system prefix, every unfinished call unit, per-conversation recent anchors and a recent tail of whole units, with bounded handoff digests on dropped ranges.".into(),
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
        let source_tokens: u32 = items.iter().fold(0_u32, |acc, item| acc.saturating_add(item.tokens));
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
            input.check_cancelled()?;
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

        let mut keep: Vec<bool> = units
            .iter()
            .enumerate()
            .map(|(index, _)| mandatory[index] || index >= tail_start)
            .collect();

        // Per-conversation recent anchor retention: when bursts in other
        // conversations push Conversation X out of the global tail, retain up
        // to `anchor_units_per_conversation` recent units for up to
        // `anchor_conversations` displaced conversations within the bounded
        // anchor budget, without ever breaking the context limit or minimum
        // compaction reduction.
        let mut anchored_tokens = 0_u32;
        if self.config.anchor_conversations > 0
            && self.config.anchor_units_per_conversation > 0
            && self.config.anchor_budget_ratio > 0.0
            && tail_start > system_units
        {
            let tail_conversations: HashSet<&str> = units[tail_start..]
                .iter()
                .flat_map(|range| items[range.clone()].iter())
                .filter_map(|item| item.conversation_key.as_deref())
                .collect();
            let base_used = mandatory_cost.saturating_add(tail_tokens);
            let reduction_ceiling = source_tokens.saturating_sub(source_tokens / 10);
            let max_room = input
                .caps
                .max_context
                .min(reduction_ceiling)
                .saturating_sub(base_used);
            let anchor_budget = ((input.caps.max_context as f32 * self.config.anchor_budget_ratio) as u32)
                .min(max_room);
            let mut per_conv: HashMap<&str, usize> = HashMap::new();
            // Each isolated anchor unit can split one dropped span into two
            // pointers; reserve an estimated 32 tokens of pointer overhead.
            const POINTER_SPLIT_OVERHEAD: u32 = 32;
            for index in (system_units..tail_start).rev() {
                if keep[index] {
                    continue;
                }
                let unit_items = &items[units[index].clone()];
                let Some(conv_key) = unit_items
                    .iter()
                    .rev()
                    .find_map(|item| item.conversation_key.as_deref())
                else {
                    continue;
                };
                if tail_conversations.contains(conv_key) {
                    continue;
                }
                let existing = per_conv.get(conv_key).copied().unwrap_or(0);
                if existing == 0 && per_conv.len() >= self.config.anchor_conversations {
                    continue;
                }
                if existing >= self.config.anchor_units_per_conversation {
                    continue;
                }
                let unit_cost = unit_items
                    .iter()
                    .fold(0_u32, |used, item| used.saturating_add(item.tokens));
                let total_cost = unit_cost.saturating_add(POINTER_SPLIT_OVERHEAD);
                if anchored_tokens.saturating_add(total_cost) > anchor_budget {
                    continue;
                }
                keep[index] = true;
                anchored_tokens = anchored_tokens.saturating_add(total_cost);
                *per_conv.entry(conv_key).or_insert(0) += 1;
            }
        }

        // First collect verbatim units and dropped spans so we know exact
        // remaining headroom before attaching bounded handoff digests.
        enum Segment {
            Verbatim(std::ops::Range<usize>),
            Dropped(usize, usize),
        }
        let plan_segments = |keep: &[bool]| -> (Vec<Segment>, u32) {
            #[cfg(test)]
            PLAN_SEGMENTS_CALLS.with(|c| c.set(c.get() + 1));
            let mut segments = Vec::new();
            let mut dropped: Option<(usize, usize)> = None;
            for (index, unit) in units.iter().enumerate() {
                if keep[index] {
                    if let Some((start, end)) = dropped.take() {
                        segments.push(Segment::Dropped(start, end));
                    }
                    segments.push(Segment::Verbatim(unit.clone()));
                } else {
                    dropped =
                        Some(dropped.map_or((unit.start, unit.end), |(start, _)| (start, unit.end)));
                }
            }
            if let Some((start, end)) = dropped {
                segments.push(Segment::Dropped(start, end));
            }
            let base_window_tokens = segments.iter().fold(0_u32, |acc, seg| match seg {
                Segment::Verbatim(range) => items[range.clone()]
                    .iter()
                    .fold(acc, |sum, item| sum.saturating_add(item.tokens)),
                Segment::Dropped(start, end) => {
                    acc.saturating_add(pointer(&items[*start..*end]).tokens())
                }
            });
            (segments, base_window_tokens)
        };
        let (mut segments, mut base_window_tokens) = plan_segments(&keep);
        if !segments.iter().any(|seg| matches!(seg, Segment::Dropped(..))) {
            return Err(PolicyError::NoReduction);
        }

        // Each pointer repeats the full hygiene suffix, so splitting dropped
        // spans with optional tail/anchor units can cost far more than
        // POINTER_SPLIT_OVERHEAD and overshoot the offered capacity. Shed only
        // optional units (oldest anchors, then oldest tail units) until the
        // window fits or only mandatory keeps remain; never drop must-keep
        // units and never relax the capacity limit.
        if base_window_tokens > input.caps.max_context {
            let optional: Vec<usize> = (system_units..units.len())
                .filter(|&index| keep[index] && !mandatory[index])
                .collect();
            if optional.is_empty() || mandatory_cost > input.caps.max_context {
                // Mandatory-only keeps already exceed room (or no optional
                // keeps remain): drop all optional in a single replan.
                for &index in &optional {
                    keep[index] = false;
                }
                input.check_cancelled()?;
                (segments, base_window_tokens) = plan_segments(&keep);
            } else {
                // Mandatory-only keeps fit (mandatory_cost <= max_context), so
                // prefix length hi = optional.len() (all optional dropped) is a
                // known fitting bound and lo = 0 is over budget. Binary search
                // keeps hi feasible (cost(hi) <= max_context) with sublinear
                // replans, but segment cost can be non-monotone so it only
                // returns a fitting window and does not guarantee minimum drops.
                let base_keep = keep.clone();
                let mut lo = 0usize;
                let mut hi = optional.len();
                let mut fitting: Option<(Vec<Segment>, u32)> = None;
                while lo + 1 < hi {
                    input.check_cancelled()?;
                    let mid = lo + (hi - lo) / 2;
                    let mut candidate_keep = base_keep.clone();
                    for &index in &optional[..mid] {
                        candidate_keep[index] = false;
                    }
                    let (candidate_segments, candidate_tokens) = plan_segments(&candidate_keep);
                    if candidate_tokens <= input.caps.max_context {
                        hi = mid;
                        fitting = Some((candidate_segments, candidate_tokens));
                    } else {
                        lo = mid;
                    }
                }
                keep = base_keep;
                for &index in &optional[..hi] {
                    keep[index] = false;
                }
                if let Some((candidate_segments, candidate_tokens)) = fitting {
                    segments = candidate_segments;
                    base_window_tokens = candidate_tokens;
                } else {
                    input.check_cancelled()?;
                    (segments, base_window_tokens) = plan_segments(&keep);
                }
            }
            debug_assert!(mandatory_cost > input.caps.max_context || base_window_tokens <= input.caps.max_context);
        }
        let reduction_ceiling = source_tokens.saturating_sub(source_tokens / 10);
        let digest_headroom = input
            .caps
            .max_context
            .min(reduction_ceiling)
            .saturating_sub(base_window_tokens);
        let mut remaining_digest_tokens = digest_headroom;

        let mut entries = Vec::new();
        for seg in segments {
            input.check_cancelled()?;
            match seg {
                Segment::Verbatim(range) => {
                    entries.extend(
                        items[range]
                            .iter()
                            .map(|i| WindowEntry::Verbatim { at: i.at, tokens: i.tokens }),
                    );
                }
                Segment::Dropped(start, end) => {
                    let slice = &items[start..end];
                    let slice_tokens: u32 = slice
                        .iter()
                        .fold(0_u32, |acc, item| acc.saturating_add(item.tokens));
                    let bare_tokens = pointer(slice).tokens();
                    let per_span_cap = remaining_digest_tokens
                        .min(slice_tokens.saturating_sub(bare_tokens))
                        .min((self.config.handoff_digest_max_chars / 2) as u32);
                    let ptr = pointer_with_digest(
                        slice,
                        self.config.include_handoff_digest,
                        self.config.handoff_digest_max_chars,
                        per_span_cap,
                    );
                    let extra = ptr.tokens().saturating_sub(bare_tokens);
                    remaining_digest_tokens = remaining_digest_tokens.saturating_sub(extra);
                    entries.push(ptr);
                }
            }
        }

        let mut carried_calls: Vec<String> = unresolved.into_iter().collect();
        carried_calls.sort();
        let cost = CostReport {
            source_tokens,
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
        if !valid(config.trigger_ratio)
            || !valid(config.recent_ratio)
            || !(0.0..=0.5).contains(&config.anchor_budget_ratio)
        {
            return Err(std::io::Error::other("budget compact ratios must be in range"));
        }
        Ok(ValidBudgetConfig(config))
    }

    async fn apply(&self, ctx: Context, input: &ValidBudgetConfig) -> Result<(), std::io::Error> {
        install_on(&ctx, Arc::new(BudgetCompact::new(input.0)))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_context_policy::{
        CallStatus, ItemKind, MemoryHistory, ModelCaps, PolicyRegistry,
    };

    fn fixture(n_rounds: usize) -> (MemoryHistory, u32) {
        let history = MemoryHistory::new();
        history.append(ItemKind::System, "system prompt", 50);
        let pend_indices: std::collections::HashSet<usize> = (0..6)
            .map(|k| k * n_rounds / 6 + 1)
            .collect();
        for r in 0..n_rounds {
            if pend_indices.contains(&r) {
                history.append_in_conversation(
                    ItemKind::ToolCall {
                        call_id: format!("pend-{r}"),
                        tool: "ssh".into(),
                        args_ref: "ref".into(),
                        status: CallStatus::Pending,
                    },
                    "ssh host deploy",
                    20,
                    Some(format!("pend-conv-{r}")),
                );
            }
            history.append_in_conversation(
                ItemKind::User,
                format!("u{r}"),
                4,
                Some(format!("conv-{}", r % 32)),
            );
            let args = format!(
                "{{\"audience\":\"group\",\"id\":\"{}\",\"text\":\"{}\"}}",
                10_000 + r,
                "preview text ".repeat(8)
            );
            history.append_in_conversation(
                ItemKind::ToolCall {
                    call_id: format!("send-{r}"),
                    tool: format!("send_msg_{}", r % 4),
                    args_ref: "ref".into(),
                    status: CallStatus::Executed { ok: true },
                },
                &args,
                estimate_tokens(&args),
                None,
            );
            history.append_in_conversation(
                ItemKind::ToolCall {
                    call_id: format!("unk-{r}"),
                    tool: "exec_shell".into(),
                    args_ref: "ref".into(),
                    status: CallStatus::Unknown,
                },
                "unknown",
                4,
                None,
            );
        }
        for n in 0..4_000 {
            history.append_in_conversation(
                ItemKind::User,
                format!("t{n}"),
                4,
                Some("conv-tail".into()),
            );
        }
        let used: u32 = history.snapshot().iter().map(|i| i.tokens).sum();
        (history, used)
    }

    #[test]
    fn optional_shedding_uses_sublinear_replans_and_fits_room() {
        let cfg = BudgetConfig {
            recent_ratio: 0.5,
            anchor_conversations: 32,
            anchor_units_per_conversation: 16,
            anchor_budget_ratio: 0.5,
            ..BudgetConfig::default()
        };
        let (history, used) = fixture(6_000);
        let raw_len = history.snapshot().len();
        let caps = ModelCaps { model_id: "m".into(), max_context: 22_000, vision: None };
        let registry = PolicyRegistry::new();
        registry.install(Arc::new(BudgetCompact::new(cfg))).unwrap();

        PLAN_SEGMENTS_CALLS.with(|c| c.set(0));
        let (window, _) = registry
            .prepare(&history, &caps, used)
            .expect("mandatory keeps well inside room must fit after shedding optional units");
        let plan_calls = PLAN_SEGMENTS_CALLS.with(|c| c.get());
        assert!(window.cost.window_tokens <= caps.max_context, "window {} > room {}", window.cost.window_tokens, caps.max_context);
        assert!(plan_calls <= 24, "shedding took {plan_calls} plan_segments passes (w={}); expected sublinear replanning", window.cost.window_tokens);
        assert!(window.cost.window_tokens < used);
        assert_eq!(window.cost.frames, 0);
        assert!(window.derivatives.is_empty());
        for seq in (1..6_000usize).step_by(1_000) {
            assert!(window.carried_calls.contains(&format!("pend-{seq}")), "pending pend-{seq} must stay carried");
        }
        assert_eq!(history.snapshot().len(), raw_len, "raw history is never deleted");

        let starved = ModelCaps { model_id: "m".into(), max_context: 200, vision: None };
        assert!(registry.prepare(&history, &starved, used).is_err(), "room below mandatory floor still refuses");
    }
}

