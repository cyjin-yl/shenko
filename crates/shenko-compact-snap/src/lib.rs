//! Snapcompact — an independently installable ContextPolicy plugin.
//!
//! Follows OMP `0b5c27a` snapcompact 18.12.6: bounded, normalized archive text
//! (tool output/arguments truncated, `truncated_chars` recorded) is rendered
//! locally into dense PNG frames for a vision model to read back; the head and
//! recent tail stay as text, and no summary model is called. Frames are lossy
//! derivatives: every archived range keeps a pointer to its raw events.
//! Enabled only for a model with real vision input; otherwise it reports
//! Unavailable and the registry falls back to another installed strategy.
use std::borrow::Cow;
use std::sync::Arc;
use std::time::Instant;

use cordis_core::{Context, InjectSpec, Plugin, PreparedChange, Service};
use shenko_context_policy::{
    Availability, CONTRACT_VERSION, ContextInput, ContextPolicy, CostReport, Derivative,
    HandoffDigestConfig, HistoryItem, ItemKind, ModelCaps, PolicyError, PolicyManifest,
    PolicyRegistry, PreparedWindow, TriggerInput, WindowEntry, compaction_handoff_digest,
    estimate_tokens, install_on, unit_is_unfinished, units, unknown_call_pointer_suffix,
    unresolved_calls,
};

pub mod render;

pub const POLICY_ID: &str = "snapcompact";

#[derive(Debug, Clone, PartialEq)]
pub struct SnapConfig {
    /// Compact once used tokens exceed this share of the image-request limit.
    pub trigger_ratio: f32,
    /// Leading conversation (after the system prefix) kept as text.
    pub head_tokens: u32,
    /// Share of the image-request limit the recent text tail may use.
    pub tail_ratio: f32,
    pub max_tool_output_chars: usize,
    pub max_tool_args_chars: usize,
    /// 抗锯齿字号，10–12 像素。每个全角字占两格。
    pub font_px: u32,
    /// 仅显式设置时读取本地字体。不可用或缺字时回退内嵌字体。
    pub font_path: Option<std::path::PathBuf>,
    /// 每行的半角格数。
    pub columns: u32,
    /// 每帧行数，每行另留两个像素的行间距。
    pub rows_per_frame: u32,
    /// Above this share of glyph-less characters in any one record, the frame
    /// is unreadable even after escaping: the record would be read back as
    /// mostly markers instead of text.
    pub max_unrenderable_ratio: f32,
    /// Smallest image-request limit at which the strategy is fully available.
    pub min_image_context: u32,
    /// Attach a bounded structural handoff digest to frame pointer entries.
    pub include_handoff_digest: bool,
    /// Character ceiling for one archived range's handoff digest.
    pub handoff_digest_max_chars: usize,
}

impl Default for SnapConfig {
    fn default() -> Self {
        Self {
            trigger_ratio: 0.85,
            head_tokens: 1024,
            tail_ratio: 0.25,
            max_tool_output_chars: 2000,
            max_tool_args_chars: 500,
            font_px: 12,
            font_path: None,
            columns: 160,
            rows_per_frame: 64,
            max_unrenderable_ratio: 0.5,
            min_image_context: 8192,
            include_handoff_digest: true,
            handoff_digest_max_chars: 1600,
        }
    }
}

#[derive(Debug, Clone)]
pub struct SnapCompact {
    config: SnapConfig,
}

impl SnapCompact {
    pub fn new(config: SnapConfig) -> Self {
        Self { config }
    }

    /// The default configuration document of this strategy.
    pub fn default_config() -> serde_json::Value {
        let config = SnapConfig::default();
        serde_json::json!({
            "trigger_ratio": config.trigger_ratio,
            "head_tokens": config.head_tokens,
            "tail_ratio": config.tail_ratio,
            "max_tool_output_chars": config.max_tool_output_chars,
            "max_tool_args_chars": config.max_tool_args_chars,
            "font_px": config.font_px,
            "font_path": config.font_path,
            "columns": config.columns,
            "rows_per_frame": config.rows_per_frame,
            "max_unrenderable_ratio": config.max_unrenderable_ratio,
            "min_image_context": config.min_image_context,
            "include_handoff_digest": config.include_handoff_digest,
            "handoff_digest_max_chars": config.handoff_digest_max_chars,
        })
    }

    /// Read a configuration document. A malformed field is an error, never a
    /// silently ignored default.
    pub fn config_from_json(value: &serde_json::Value) -> Result<SnapConfig, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "snapcompact configuration must be an object".to_string())?;
        let default = SnapConfig::default();
        let number = |key: &str, fallback: f32| -> Result<f32, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_f64()
                    .map(|number| number as f32)
                    .ok_or_else(|| format!("snapcompact {key} must be a number")),
            }
        };
        let unsigned = |key: &str, fallback: u32| -> Result<u32, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_u64()
                    .and_then(|number| u32::try_from(number).ok())
                    .ok_or_else(|| format!("snapcompact {key} must be a non-negative integer")),
            }
        };
        let bounded = |key: &str, fallback: usize| -> Result<usize, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_u64()
                    .and_then(|number| usize::try_from(number).ok())
                    .ok_or_else(|| format!("snapcompact {key} must be a non-negative integer")),
            }
        };
        let config = SnapConfig {
            trigger_ratio: number("trigger_ratio", default.trigger_ratio)?,
            head_tokens: unsigned("head_tokens", default.head_tokens)?,
            tail_ratio: number("tail_ratio", default.tail_ratio)?,
            max_tool_output_chars: bounded("max_tool_output_chars", default.max_tool_output_chars)?,
            max_tool_args_chars: bounded("max_tool_args_chars", default.max_tool_args_chars)?,
            font_px: unsigned("font_px", default.font_px)?,
            font_path: match object.get("font_path") {
                None | Some(serde_json::Value::Null) => None,
                Some(value) => Some(value.as_str().filter(|s| !s.trim().is_empty())
                    .ok_or("snapcompact font_path must be a nonempty path or null")?.into()),
            },
            columns: unsigned("columns", default.columns)?,
            rows_per_frame: unsigned("rows_per_frame", default.rows_per_frame)?,
            max_unrenderable_ratio: number("max_unrenderable_ratio", default.max_unrenderable_ratio)?,
            min_image_context: unsigned("min_image_context", default.min_image_context)?,
            include_handoff_digest: match object.get("include_handoff_digest") {
                None => default.include_handoff_digest,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| "snapcompact include_handoff_digest must be a boolean".to_string())?,
            },
            handoff_digest_max_chars: bounded(
                "handoff_digest_max_chars",
                default.handoff_digest_max_chars,
            )?
            .min(16_384),
        };
        let ratio = |value: f32| value > 0.0 && value <= 1.0;
        if !ratio(config.trigger_ratio)
            || !ratio(config.tail_ratio)
            || !(0.0..=1.0).contains(&config.max_unrenderable_ratio)
 {
            return Err("snapcompact ratios must be in range".into());
        }
        if config.columns < 2 || config.rows_per_frame == 0 {
            return Err("snapcompact frames need at least 2 columns and 1 row".into());
        }
        if !(10..=12).contains(&config.font_px) {
            return Err("snapcompact font_px must be 10..=12".into());
        }
        Ok(config)
    }

    /// OMP Archive.text equivalent: one bounded, normalized line per event.
    ///
    /// A character the frame font has no glyph for is replaced by its
    /// explicit ASCII marker (`[U+1F449]`) and counted in `substituted`: the
    /// frame stays legible and names what it could not draw, so a few emoji
    /// in an old record never make the record unreadable. Only a record that
    /// is *mostly* glyph-less is refused, by the per-record ratio in `flush`.
    fn archive_text(&self, items: &[HistoryItem], grid: &mut render::Grid<'_>, cost: &mut CostReport) -> Result<(), render::LayoutError> {
        for item in items {
            let (label, limit) = match &item.kind {
                ItemKind::System => ("system".to_string(), usize::MAX),
                ItemKind::User => ("user".to_string(), usize::MAX),
                ItemKind::Assistant { cancelled: false } => ("assistant".to_string(), usize::MAX),
                ItemKind::AssistantReasoning => ("assistant reasoning".to_string(), usize::MAX),
                ItemKind::Assistant { cancelled: true } => {
                    ("assistant CANCELLED, not executed".to_string(), usize::MAX)
                }
                ItemKind::ToolCall { call_id, tool, status, .. } => {
                    (format!("call {call_id} {tool} {status:?}"), self.config.max_tool_args_chars)
                }
                ItemKind::ToolResult { call_id, status } => {
                    (format!("result {call_id} {status:?}"), self.config.max_tool_output_chars)
                }
                ItemKind::Other { event_type, role } => (format!("{event_type} (role={role})"), usize::MAX),
            };
            let ink = match item.kind {
                ItemKind::User => render::Ink::User,
                ItemKind::Assistant { .. } | ItemKind::AssistantReasoning => render::Ink::Assistant,
                ItemKind::ToolCall { .. } | ItemKind::ToolResult { .. } => render::Ink::Tool,
                _ => render::Ink::Meta,
            };
            grid.label(&format!("[#{} {label}] ", item.at.seq), ink)?;
            let mut syntax = render::Syntax::default();
            // Count even the discarded suffix for provenance, but never
            // allocate its normalized copy or a list of marker positions.
            let mut total = 0usize;
            for (offset, c) in item.text.char_indices() {
                if !c.is_control() && !render::has_glyph(c) {
                    let marker = render::escape(c);
                    if total < limit {
                        cost.unrenderable_chars += 1;
                        grid.extend(&marker[..marker.len().min(limit - total)])?;
                    }
                    total += marker.len();
                } else {
                    if total < limit {
                        let (c, ink) = syntax.next(&item.text[offset..], c, limit - total);
                        grid.push(if c != '\n' && c.is_control() { ' ' } else { c }, ink)?;
                    }
                    total += 1;
                }
            }
            if total > limit {
                grid.extend(&format!(" …[{} chars truncated]", total - limit))?;
                cost.truncated_chars += (total - limit) as u64;
            }
            grid.push('\n', render::Ink::Text)?;
            for image in &item.images { grid.thumbnail(image, item.at.seq)?; }
        }
        Ok(())
    }
}

impl ContextPolicy for SnapCompact {
    fn manifest(&self) -> PolicyManifest {
        PolicyManifest {
            id: POLICY_ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract: CONTRACT_VERSION,
            requires: vec!["vision".into()],
            provides: vec!["context.snap-window".into()],
            summary: "Renders a bounded, normalized archive of the middle history into dense PNG frames a vision model reads back; the head and tail stay text.".into(),
            dependencies: Vec::new(),
        }
    }

    fn availability(&self, caps: &ModelCaps) -> Availability {
        match caps.image_request_context() {
            None => Availability::Unavailable(format!("model {} has no vision input", caps.model_id)),
            Some(limit) if limit < self.config.min_image_context => Availability::Degraded(format!(
                "image requests limited to {limit} tokens on {}",
                caps.model_id
            )),
            Some(_) => Availability::Available,
        }
    }

    fn should_compact(&self, trigger: &TriggerInput<'_>) -> bool {
        trigger.caps.image_request_context().is_some_and(|limit| {
            trigger.used_tokens as f32 > limit as f32 * self.config.trigger_ratio
        })
    }

    fn prepare(&self, input: &ContextInput<'_>) -> Result<PreparedWindow, PolicyError> {
        let (Some(vision), Some(limit)) = (input.caps.vision, input.caps.image_request_context())
        else {
            return Err(PolicyError::Unavailable(format!(
                "model {} has no vision input",
                input.caps.model_id
            )));
        };
        let room = input.reserved.image_request_context()
            .ok_or_else(|| PolicyError::Unavailable("no reserved image context".into()))?;
        let items = input.items;
        let units = units(items);
        let unresolved = unresolved_calls(items);
        let tokens_of = |u: &std::ops::Range<usize>| -> u32 {
            items[u.start..u.end].iter().map(|i| i.tokens).sum()
        };

        // System prefix, then a text head, as OMP keeps the opening context.
        let mut head_end = units
            .iter()
            .take_while(|u| items[u.start..u.end].iter().all(|i| i.kind == ItemKind::System))
            .count();
        let mut head_tokens = 0;
        while head_end < units.len() && head_tokens + tokens_of(&units[head_end]) <= self.config.head_tokens {
            head_tokens += tokens_of(&units[head_end]);
            head_end += 1;
        }
        // Recent text tail.
        let tail_budget = (limit as f32 * self.config.tail_ratio) as u32;
        let mut tail_start = units.len();
        let mut tail_tokens = 0;
        while tail_start > head_end {
            let tokens = tokens_of(&units[tail_start - 1]);
            if tail_tokens + tokens > tail_budget && tail_start < units.len() {
                break;
            }
            tail_tokens += tokens;
            tail_start -= 1;
        }

        let started = Instant::now();
        // Account for all retained units before any image work. The target
        // guides tail selection; the hard reservation bounds the entire cut.
        let keep = |index: usize, unit: &std::ops::Range<usize>| {
            index < head_end || index >= tail_start
                || unit_is_unfinished(&items[unit.clone()], &unresolved)
        };
        let mut charged = units.iter().enumerate().filter(|(i, u)| keep(*i, u))
            .fold(0u32, |sum, (_, unit)| sum.saturating_add(tokens_of(unit)));
        let mut cost = CostReport::default();
        let mut spans = Vec::new();
        let mut start = None;
        // A span ends at each retained unit. Borrow the original items and
        // stream normalized glyphs through a count-only layout. No page is
        // painted until every span and pointer has passed the budget gate.
        for (index, unit) in units.iter().enumerate() {
            input.check_cancelled()?;
            if !keep(index, unit) {
                start.get_or_insert(unit.start);
                continue;
            }
            let Some(first) = start.take() else { continue };
            let archived = &items[first..unit.start];
            let (from, to) = (items[first].at.seq, items[unit.start - 1].at.seq);
            let mut grid = render::Grid::count(
                &self.config, vision.patch_px,
                room.saturating_sub(charged),
            ).ok_or_else(|| PolicyError::FrameUnreadable("invalid frame or patch geometry".into()))?;
            self.archive_text(archived, &mut grid, &mut cost)
                .map_err(|error| match error {
                    render::LayoutError::OverBudget(partial) => PolicyError::OverBudget {
                        window: charged.saturating_add(partial), limit: room,
                    },
                    render::LayoutError::Encoding => PolicyError::FrameUnreadable("PNG encoding failed".into()),
                    render::LayoutError::PageTooLarge => PolicyError::FrameUnreadable(
                        "frame exceeds the 16 MiB indexed page limit".into(),
                    ),
                })?;
            charged = charged.saturating_add(grid.tokens);
            // Judged per record: long tool output must not dilute an unreadable
            // user message below the threshold. Every glyph-less character
            // below the threshold is escaped by `archive_text`, so the frame
            // stays legible; above it the record is mostly markers and is
            // refused instead of shipped as if readable.
            for item in archived {
                let total = item.text.chars().filter(|c| !c.is_whitespace()).count().max(1);
                let missing = item.text.chars().filter(|&c| !c.is_whitespace() && !render::has_glyph(c)).count();
                if missing as f32 / total as f32 > self.config.max_unrenderable_ratio {
                    return Err(PolicyError::FrameUnreadable(format!(
                        "{missing} of {total} characters in seq {} have no glyph in the frame font",
                        item.at.seq
                    )));
                }
            }
            let mut note = match unknown_call_pointer_suffix(archived) {
                Some(suffix) => format!(
                    "[seq {from}..={to} shown as {} rendered frame(s): a lossy derivative of bounded text and available previews, not the raw record{suffix}; read raw events by seq or event id through the history tools]",
                    grid.frames
                ),
                None => format!(
                    "[seq {from}..={to} shown as {} rendered frame(s): a lossy derivative of bounded text and available previews, not the raw record; read raw events by seq or event id through the history tools]",
                    grid.frames
                ),
            };
            let base_tokens = estimate_tokens(&note);
            let archived_tokens: u32 = archived
                .iter()
                .fold(0_u32, |acc, item| acc.saturating_add(item.tokens));
            let digest_cap = (archived_tokens / 4).min((self.config.handoff_digest_max_chars / 2) as u32);
            if self.config.include_handoff_digest
                && self.config.handoff_digest_max_chars >= 120
                && digest_cap >= 40
            {
                let digest_cfg = HandoffDigestConfig {
                    max_chars: self.config.handoff_digest_max_chars.min((digest_cap as usize) * 2),
                    ..HandoffDigestConfig::default()
                };
                if let Some(digest) = compaction_handoff_digest(archived, &digest_cfg) {
                    let candidate = format!("{note}\n{digest}");
                    if estimate_tokens(&candidate).saturating_sub(base_tokens) <= digest_cap {
                        note = candidate;
                    }
                }
            }
            let tokens = estimate_tokens(&note);
            charged = charged.saturating_add(tokens);
            if charged > room {
                return Err(PolicyError::OverBudget { window: charged, limit: room });
            }
            spans.push((first..unit.start, WindowEntry::Pointer { from, to, note, tokens }));
        }
        // The most recent unit is always retained, so every span was closed.
        if spans.is_empty() { return Err(PolicyError::NoReduction); }
        let mut entries = Vec::new();
        let mut derivatives = Vec::new();
        let mut painter = render::Painter::new(&self.config);
        let mut cursor = 0;
        let verbatim = |item: &HistoryItem| WindowEntry::Verbatim { at: item.at, tokens: item.tokens };
        for (range, pointer) in spans {
            input.check_cancelled()?;
            entries.extend(items[cursor..range.start].iter().map(verbatim));
            entries.push(pointer);
            cursor = range.end;
            let (from, to) = (items[range.start].at.seq, items[range.end - 1].at.seq);
            let mut grid = render::Grid::paint(&self.config, &mut painter)
                .ok_or_else(|| PolicyError::FrameUnreadable("invalid painting geometry".into()))?;
            self.archive_text(&items[range], &mut grid, &mut CostReport::default())
                .map_err(|_| PolicyError::FrameUnreadable("painting exceeded preflight bounds".into()))?;
            let frames = grid.finish().map_err(|_| PolicyError::FrameUnreadable("PNG encoding failed".into()))?;
            cost.unrenderable_chars += frames.unrenderable;
            for frame in frames.pngs {
                let tokens = frame.width.div_ceil(vision.patch_px) * frame.height.div_ceil(vision.patch_px);
                // A frame is a real image or it is not a frame: the PNG
                // signature is checked before the derivative is stored, so a
                // text fallback can never travel as image proof.
                if !render::is_png(&frame.png) {
                    return Err(PolicyError::FrameUnreadable(format!(
                        "rendered frame for raw seq {from}..={to} is not a PNG image"
                    )));
                }
                cost.image_bytes += frame.png.len() as u64;
                cost.vision_tokens_estimate += tokens;
                cost.frames += 1;
                cost.frame_pixels += u64::from(frame.width) * u64::from(frame.height);
                derivatives.push(Derivative::new("image/png", frame.png));
                entries.push(WindowEntry::Image { from, to, derivative: derivatives.len() - 1, tokens });
            }
        }
        entries.extend(items[cursor..].iter().map(verbatim));
        cost.render_micros = started.elapsed().as_micros() as u64;
        cost.source_tokens = items.iter().map(|i| i.tokens).sum();
        cost.window_tokens = entries.iter().map(WindowEntry::tokens).sum();

        let mut carried_calls: Vec<String> = unresolved.into_iter().collect();
        carried_calls.sort();
        Ok(PreparedWindow {
            base: input.base,
            policy: self.manifest(),
            entries,
            carried_calls,
            derivatives,
            cost,
        })
    }
}

/// The installable plugin, independent of budget compact: either can be
/// installed, updated, disposed or replaced without the other.
pub struct SnapCompactPlugin;

/// A config that passed [`SnapCompactPlugin`]'s `prepare`. It is the plugin's
/// only Cordis Input, so a same-Fiber update cannot skip validation.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidSnapConfig(SnapConfig);

impl ValidSnapConfig {
    pub fn config(&self) -> SnapConfig {
        self.0.clone()
    }
}

impl SnapCompactPlugin {
    /// Validate `config` and seal it as an in-place update for this plugin's
    /// Fiber (`FiberHandle::update`), independent of budget compact.
    pub fn update(config: SnapConfig) -> Result<PreparedChange, std::io::Error> {
        Ok(PreparedChange::from_input::<Self>(Self.prepare(config)?))
    }
}

impl Plugin for SnapCompactPlugin {
    type Config = SnapConfig;
    type Input = ValidSnapConfig;
    type PrepareError = std::io::Error;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(POLICY_ID)
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(PolicyRegistry::NAME)
    }

    fn prepare(&self, config: SnapConfig) -> Result<ValidSnapConfig, std::io::Error> {
        if config.columns < 2 || config.rows_per_frame == 0 {
            return Err(std::io::Error::other("snapcompact frames need at least 2 columns and 1 row"));
        }
        let ratio = |r: f32| r > 0.0 && r <= 1.0;
        if !ratio(config.trigger_ratio)
            || !ratio(config.tail_ratio)
            || !(0.0..=1.0).contains(&config.max_unrenderable_ratio)
        {
            return Err(std::io::Error::other("snapcompact ratios must be in range"));
        }
        if !(10..=12).contains(&config.font_px) {
            return Err(std::io::Error::other("snapcompact font_px must be 10..=12"));
        }
        Ok(ValidSnapConfig(config))
    }

    async fn apply(&self, ctx: Context, input: &ValidSnapConfig) -> Result<(), std::io::Error> {
        install_on(&ctx, Arc::new(SnapCompact::new(input.config())))?;
        Ok(())
    }
}
