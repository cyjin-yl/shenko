//! Notes-backed rollover compact — an independently installable ContextPolicy
//! plugin ("OMP notes-backed windows").
//!
//! The adopted behaviour is the installed OMP rollover contract (docs
//! `compaction.md`, "Experimental notes-backed context windows"; the SPEC pins
//! OMP `0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0` and snapcompact 18.12.6):
//!
//! * a rollover starts a new window at a safe boundary and retains the latest
//!   visible notebook plus complete recent tool-call/result units — no
//!   summarization model is called;
//! * the notebook travels as its own typed entry (`WindowEntry::Note`) and
//!   every stand-in keeps exactly the raw range of the dropped run it stands
//!   for. A notebook never gets a range: an invented one would claim raw
//!   events another entry already shows, double-count them, be discarded by
//!   the first raw restoration of that range, and hide the working state from
//!   a window that drops nothing;
//! * an explicit request for a new window at the next safe boundary is a
//!   boundary the model asked for, so it cuts a window even when a small
//!   history drops nothing. Such a window carries the complete recent units
//!   and unresolved calls verbatim and invents no range for the notebook,
//!   which stays journaled and readable through the `read` operation;
//! * the notebook is branch-journaled: a replacement is a new revision of this
//!   scope, and clearing it hides the notebook without deleting its history;
//! * the raw history is never rewritten, so the original events remain
//!   recoverable by seq/event id through the installed history read/grep
//!   definition (`history.query`);
//! * near the automatic threshold the model receives a once-per-window
//!   reminder to save its working state.
//!
//! Intentional differences from OMP, kept explicit:
//!
//! * OMP's `context_notes` / `new_context` tool names are not copied. This
//!   product installs one native definition, `context.notebook`, whose `read`,
//!   `replace`, `clear` and `rollover` operations cover the same behaviour and
//!   whose withdrawal follows the policy unit's own Fiber.
//! * OMP rebinds the notebook to the session branch directly; here the notebook
//!   revision belongs to the context chain's branch scope, and the window cut
//!   records the raw leaf it read, so a stale notebook can never be attached to
//!   a younger window by accident.
//! * OMP's `history://current/full` URI does not exist here; the original
//!   evidence path is the caller's own committed raw session through
//!   `history.query`, which is equally immutable and window-independent.
use std::borrow::Cow;
use std::sync::Arc;

use cordis_core::{Context, InjectSpec, Plugin, Service};
use shenko_context_policy::{
    Availability, CONTRACT_VERSION, ContextInput, ContextPolicy, CostReport, HandoffDigestConfig,
    HistoryItem, ItemKind, ModelCaps, NoteRevision, NotesJournal, PointerHygieneConfig,
    PolicyError, PolicyManifest, PolicyRegistry, PreparedWindow, TriggerInput, WindowEntry,
    compaction_handoff_digest, compaction_pointer_hygiene_suffix, estimate_tokens, install_on,
    unit_is_unfinished, units, unresolved_calls,
};

pub mod notebook_task;

pub use notebook_task::ContextNotebookHandler;

pub const POLICY_ID: &str = "notes-rollover-compact";

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RolloverConfig {
    /// Automatic trigger: start a new window once the used input exceeds this
    /// share of the model context. An explicit rollover request fires earlier.
    pub trigger_ratio: f32,
    /// Share of the model context at which the once-per-window reminder to
    /// save working state is issued. It never cuts a window by itself.
    pub reminder_ratio: f32,
    /// Complete recent units retained verbatim. Unfinished call units are
    /// always retained whatever this value is.
    pub retain_units: usize,
    /// Configurable hygiene for compacted pointer notes (newest-first unknown
    /// refs, archived acknowledged-unknown count, and confirmed outbound
    /// publication summaries).
    pub hygiene: PointerHygieneConfig,
    /// Attach a bounded structural handoff digest to dropped pointer ranges.
    pub include_handoff_digest: bool,
    /// Character ceiling for one dropped range's handoff digest.
    pub handoff_digest_max_chars: usize,
}

impl Default for RolloverConfig {
    fn default() -> Self {
        Self {
            trigger_ratio: 0.85,
            reminder_ratio: 0.7,
            retain_units: 4,
            hygiene: PointerHygieneConfig::default(),
            include_handoff_digest: true,
            handoff_digest_max_chars: 2400,
        }
    }
}

#[derive(Clone)]
pub struct NotesRollover {
    config: RolloverConfig,
    notes: Arc<dyn NotesJournal>,
}

impl NotesRollover {
    pub fn new(config: RolloverConfig, notes: Arc<dyn NotesJournal>) -> Self {
        Self { config, notes }
    }

    /// The default configuration document of this strategy.
    pub fn default_config() -> serde_json::Value {
        let config = RolloverConfig::default();
        serde_json::json!({
            "trigger_ratio": config.trigger_ratio,
            "reminder_ratio": config.reminder_ratio,
            "retain_units": config.retain_units,
            "max_unknown_refs": config.hygiene.max_unknown_refs,
            "show_acknowledged_count": config.hygiene.show_acknowledged_count,
            "max_confirmed_publications": config.hygiene.max_confirmed_publications,
            "include_handoff_digest": config.include_handoff_digest,
            "handoff_digest_max_chars": config.handoff_digest_max_chars,
        })
    }

    /// Read a configuration document. A malformed field is an error, never a
    /// silently ignored default.
    pub fn config_from_json(value: &serde_json::Value) -> Result<RolloverConfig, String> {
        let object = value
            .as_object()
            .ok_or_else(|| "notes rollover configuration must be an object".to_string())?;
        let default = RolloverConfig::default();
        let ratio = |key: &str, fallback: f32| -> Result<f32, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_f64()
                    .map(|number| number as f32)
                    .ok_or_else(|| format!("notes rollover {key} must be a number")),
            }
        };
        let bounded_usize = |key: &str, fallback: usize, max: usize| -> Result<usize, String> {
            match object.get(key) {
                None => Ok(fallback),
                Some(value) => value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= max)
                    .ok_or_else(|| format!("notes rollover {key} must be an integer in 0..={max}")),
            }
        };
        let config = RolloverConfig {
            trigger_ratio: ratio("trigger_ratio", default.trigger_ratio)?,
            reminder_ratio: ratio("reminder_ratio", default.reminder_ratio)?,
            retain_units: bounded_usize("retain_units", default.retain_units, 64)?,
            hygiene: PointerHygieneConfig {
                max_unknown_refs: bounded_usize(
                    "max_unknown_refs",
                    default.hygiene.max_unknown_refs,
                    64,
                )?,
                show_acknowledged_count: match object.get("show_acknowledged_count") {
                    None => default.hygiene.show_acknowledged_count,
                    Some(value) => value.as_bool().ok_or_else(|| {
                        "notes rollover show_acknowledged_count must be a boolean".to_string()
                    })?,
                },
                max_confirmed_publications: bounded_usize(
                    "max_confirmed_publications",
                    default.hygiene.max_confirmed_publications,
                    32,
                )?,
            },
            include_handoff_digest: match object.get("include_handoff_digest") {
                None => default.include_handoff_digest,
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| "notes rollover include_handoff_digest must be a boolean".to_string())?,
            },
            handoff_digest_max_chars: match object.get("handoff_digest_max_chars") {
                None => default.handoff_digest_max_chars,
                Some(value) => value
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= 16_384)
                    .ok_or_else(|| "notes rollover handoff_digest_max_chars must be an integer in 0..=16384".to_string())?,
            },
        };
        let valid = |value: f32| value > 0.0 && value <= 1.0;
        if !valid(config.trigger_ratio) || !valid(config.reminder_ratio) {
            return Err("notes rollover ratios must be in (0, 1]".into());
        }
        Ok(config)
    }

    pub fn manifest_document() -> PolicyManifest {
        PolicyManifest {
            id: POLICY_ID.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            contract: CONTRACT_VERSION,
            // Text-only: no vision envelope is required, and no summarization
            // model is called.
            requires: Vec::new(),
            provides: vec!["context.notes-rollover".into(), "context.notebook".into()],
            summary: "Starts a new context window at a safe boundary and keeps the latest journaled notebook plus complete recent tool-call/result units; the raw history stays readable and no summarization model is called.".into(),
            dependencies: Vec::new(),
        }
    }
}

fn pointer_note(from: u64, to: u64) -> String {
    format!(
        "[history seq {from}..={to} left this window; the raw events stay readable by seq or event id through history.query]"
    )
}

/// The stand-in entry for one dropped run of complete units.
///
/// One entry per run keeps coverage exact: `from..=to` is the raw range this
/// entry stands for, so no entry claims events another entry already shows and
/// a later rehydration of a changed call can restore exactly this run.
fn stand_in(
    slice: &[HistoryItem],
    hygiene: &PointerHygieneConfig,
    include_digest: bool,
    max_digest_chars: usize,
    max_digest_tokens: u32,
) -> WindowEntry {
    let from = slice.first().map_or(0, |item| item.at.seq);
    let to = slice.last().map_or(from, |item| item.at.seq);
    let pointer = match compaction_pointer_hygiene_suffix(slice, hygiene) {
        Some(suffix) => format!(
            "[history seq {from}..={to} left this window{suffix}; the raw events stay readable by seq or event id through history.query]"
        ),
        None => pointer_note(from, to),
    };
    let base_tokens = estimate_tokens(&pointer);
    if include_digest && max_digest_chars >= 120 && max_digest_tokens >= 40 {
        let char_cap = max_digest_chars.min((max_digest_tokens as usize).saturating_mul(2));
        let digest_cfg = HandoffDigestConfig {
            max_chars: char_cap,
            ..HandoffDigestConfig::default()
        };
        if let Some(digest) = compaction_handoff_digest(slice, &digest_cfg) {
            let with_digest = format!("{pointer}\n{digest}");
            let with_tokens = estimate_tokens(&with_digest);
            if with_tokens.saturating_sub(base_tokens) <= max_digest_tokens {
                return WindowEntry::Pointer {
                    from,
                    to,
                    note: with_digest,
                    tokens: with_tokens,
                };
            }
        }
    }
    WindowEntry::Pointer { from, to, note: pointer, tokens: base_tokens }
}

/// The notebook entry: branch working state with no raw range of its own.
///
/// The revision is the journal revision the text was read from, so a committed
/// window names exactly one revision instead of a merge of two, and the entry
/// neither counts as covered raw events nor disappears when a dropped range is
/// rehydrated back into raw events.
fn notebook_entry(note: &NoteRevision) -> WindowEntry {
    WindowEntry::Note {
        revision: note.revision,
        source: note.source,
        text: note.text.clone(),
        tokens: estimate_tokens(&note.text),
    }
}

impl ContextPolicy for NotesRollover {
    fn manifest(&self) -> PolicyManifest {
        Self::manifest_document()
    }

    fn availability(&self, _caps: &ModelCaps) -> Availability {
        // The notebook is text; no model capability gates the strategy. The
        // journal is local storage, so an unreadable journal would surface as
        // a preparation error, not as a capability limit.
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
            .take_while(|unit| items[unit.start..unit.end].iter().all(|item| item.kind == ItemKind::System))
            .count();
        let keep_from = units
            .len()
            .saturating_sub(self.config.retain_units)
            .max(system_units);

        // One read of the journal head decides what this window carries: the
        // newest revision only, and nothing when the newest revision is a
        // clear. Reading the journal again after the entries were built could
        // attach a revision a concurrent replacement already retired.
        let notebook = self
            .notes
            .head()
            .map_err(|error| PolicyError::Other(format!("notebook is unreadable: {error}")))?
            .filter(|note| note.visible && !note.text.trim().is_empty());

        enum Segment {
            Verbatim(std::ops::Range<usize>),
            Dropped(usize, usize),
        }
        let mut segments = Vec::new();
        let mut dropped: Option<(usize, usize)> = None;
        for (index, unit) in units.iter().enumerate() {
            input.check_cancelled()?;
            let keep = index < system_units
                || index >= keep_from
                || unit_is_unfinished(&items[unit.clone()], &unresolved);
            if keep {
                if let Some((start, end)) = dropped.take() {
                    segments.push(Segment::Dropped(start, end));
                }
                segments.push(Segment::Verbatim(unit.clone()));
            } else {
                dropped = Some(dropped.map_or((unit.start, unit.end), |(start, _)| (start, unit.end)));
            }
        }
        if let Some((start, end)) = dropped {
            segments.push(Segment::Dropped(start, end));
        }

        let hygiene = &self.config.hygiene;
        let source_tokens: u32 = items.iter().fold(0_u32, |acc, item| acc.saturating_add(item.tokens));
        let note_tokens = notebook.as_ref().map_or(0, |note| notebook_entry(note).tokens());
        let base_window_tokens: u32 = segments.iter().fold(note_tokens, |acc, seg| match seg {
            Segment::Verbatim(range) => items[range.clone()]
                .iter()
                .fold(acc, |sum, item| sum.saturating_add(item.tokens)),
            Segment::Dropped(start, end) => acc.saturating_add(stand_in(&items[*start..*end], hygiene, false, 0, 0).tokens()),
        });
        let reduction_ceiling = if input.rollover {
            input.caps.max_context
        } else {
            source_tokens.saturating_sub(source_tokens / 10)
        };
        let mut remaining_digest_tokens = input
            .caps
            .max_context
            .min(reduction_ceiling)
            .saturating_sub(base_window_tokens);

        let mut entries = Vec::new();
        for seg in segments {
            input.check_cancelled()?;
            match seg {
                Segment::Verbatim(range) => {
                    entries.extend(
                        items[range].iter().map(|item| WindowEntry::Verbatim { at: item.at, tokens: item.tokens }),
                    );
                }
                Segment::Dropped(start, end) => {
                    let slice = &items[start..end];
                    let slice_tokens: u32 = slice.iter().fold(0_u32, |acc, item| acc.saturating_add(item.tokens));
                    let bare_tokens = stand_in(slice, hygiene, false, 0, 0).tokens();
                    let per_span_cap = remaining_digest_tokens
                        .min(slice_tokens / 4)
                        .min((self.config.handoff_digest_max_chars / 2) as u32);
                    let entry = stand_in(
                        slice,
                        hygiene,
                        self.config.include_handoff_digest,
                        self.config.handoff_digest_max_chars,
                        per_span_cap,
                    );
                    remaining_digest_tokens = remaining_digest_tokens
                        .saturating_sub(entry.tokens().saturating_sub(bare_tokens));
                    entries.push(entry);
                }
            }
        }

        // A size-triggered preparation that drops nothing is not a rollover:
        // it would replace the same raw history with the same window and cost
        // a full prefill. An explicit request is a boundary the model asked
        // for, so it still cuts a window that keeps every complete recent unit
        // and every unresolved call, even when there is nothing to drop. An
        // empty history is not a boundary in either case.
        //
        // The notebook is not a reason to cut a window: it is working state
        // carried by whichever window is cut, so it never satisfies the
        // dropped-range test below.
        let replaced = entries
            .iter()
            .any(|entry| !matches!(entry, WindowEntry::Verbatim { .. } | WindowEntry::Note { .. }));
        if items.is_empty() || (!replaced && !input.rollover) {
            return Err(PolicyError::NoReduction);
        }
        // One journal read, one entry: the window carries the latest visible
        // revision whole, ahead of the retained units, whether or not this cut
        // dropped anything. A cleared or empty notebook contributes no entry.
        if let Some(note) = &notebook {
            entries.insert(0, notebook_entry(note));
        }

        let mut carried_calls: Vec<String> = unresolved.into_iter().collect();
        carried_calls.sort();
        let cost = CostReport {
            source_tokens: items.iter().map(|item| item.tokens).sum(),
            window_tokens: entries.iter().map(WindowEntry::tokens).sum(),
            model_calls: 0,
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

/// Everything the plugin needs beyond its configuration. The note journal and
/// the registry are real services of this process, not values derived from
/// the JSON configuration document.
#[derive(Clone)]
pub struct RolloverHosts {
    pub config: RolloverConfig,
    pub notes: Arc<dyn NotesJournal>,
    pub registry: Arc<PolicyRegistry>,
}

/// A config that passed [`NotesRolloverPlugin`]'s `prepare`. It is the
/// plugin's only Cordis Input, so a same-Fiber update cannot skip validation.
#[derive(Clone)]
pub struct ValidRolloverHosts(RolloverHosts);

impl ValidRolloverHosts {
    pub fn config(&self) -> RolloverConfig {
        self.0.config
    }
}

/// The installable plugin. Disposing its Fiber uninstalls notes rollover and
/// withdraws the reminder threshold it registered; nothing else is touched.
pub struct NotesRolloverPlugin;

impl Plugin for NotesRolloverPlugin {
    type Config = RolloverHosts;
    type Input = ValidRolloverHosts;
    type PrepareError = std::io::Error;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(POLICY_ID)
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(PolicyRegistry::NAME)
    }

    fn prepare(&self, hosts: RolloverHosts) -> Result<ValidRolloverHosts, std::io::Error> {
        let valid = |r: f32| r > 0.0 && r <= 1.0;
        if !valid(hosts.config.trigger_ratio) || !valid(hosts.config.reminder_ratio) {
            return Err(std::io::Error::other("notes rollover ratios must be in (0, 1]"));
        }
        if hosts.config.retain_units > 64 {
            return Err(std::io::Error::other("notes rollover retain_units must be in 0..=64"));
        }
        if hosts.notes.scope_id() != hosts.registry.ledger().scope_id() {
            return Err(std::io::Error::other(format!(
                "notebook scope {} is not this context chain's scope {}",
                hosts.notes.scope_id(),
                hosts.registry.ledger().scope_id()
            )));
        }
        Ok(ValidRolloverHosts(hosts))
    }

    async fn apply(&self, ctx: Context, hosts: &ValidRolloverHosts) -> Result<(), std::io::Error> {
        let epoch = install_on(
            &ctx,
            Arc::new(NotesRollover::new(hosts.0.config, Arc::clone(&hosts.0.notes))),
        )?;
        // The reminder threshold is this strategy's configuration, so it is
        // registered with this installation's epoch and withdrawn with it.
        let registry = Arc::clone(&hosts.0.registry);
        registry.set_reminder_threshold(epoch, hosts.0.config.reminder_ratio);
        ctx.effect_sync(move || registry.clear_reminder_threshold(epoch))
            .map_err(std::io::Error::other)?;
        Ok(())
    }
}
