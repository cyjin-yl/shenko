//! Stable history references and call units.
//!
//! The raw session ledger (#6) and history child (#14) own the real storage;
//! policies only see this read-only view, addressed by sequence and event id.
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;

use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use shenko_types::ids::EntityId;
use shenko_types::operation::{EffectStatus, OperationOutcome, OperationState};

/// Stable address of one committed raw event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ItemRef {
    pub seq: u64,
    pub event_id: EntityId,
}

/// Execution-ledger status of a tool call. Only the ledger may change it; a
/// window must never present Pending/Unknown/AcknowledgedUnknown/Cancelled as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallStatus {
    Pending,
    Executed { ok: bool },
    Cancelled,
    Unknown,
    /// Subject explicitly acknowledged this unknown external effect (X11);
    /// the operation stays Reconciling / Unknown and is not rewritten as failed
    /// or succeeded, but the call exits mandatory verbatim retention.
    AcknowledgedUnknown,
}

impl CallStatus {
    pub fn is_resolved(self) -> bool {
        matches!(self, Self::Executed { .. } | Self::Cancelled)
    }

    /// Only actively executing calls (`Prepared` / `InFlight`) must stay
    /// verbatim as whole units during compaction. Unacknowledged `Unknown`
    /// calls may be replaced by compact recoverable reference pointers, and
    /// `AcknowledgedUnknown` (X11) is compressible too.
    pub fn requires_verbatim(self) -> bool {
        matches!(self, Self::Pending)
    }

    /// Calls that remain unfinished and unacknowledged (`Pending` or `Unknown`).
    /// `AcknowledgedUnknown` is excluded because the subject explicitly
    /// accepted the unknown external effect under X11.
    pub fn is_unfinished(self) -> bool {
        matches!(self, Self::Pending | Self::Unknown)
    }

    /// Status as the execution ledger records it (X03), which
    /// overrides whatever a session event claims. Only a resolved operation
    /// without contradictory evidence is Executed or Cancelled; an operation
    /// being reconciled, interrupted, resolved without outcome, or failed with
    /// effects of unknown extent stays Unknown so it is never shown as settled.
    pub fn from_operation(
        state: OperationState,
        outcome: Option<OperationOutcome>,
        outcome_conflict: bool,
        effect: EffectStatus,
    ) -> Self {
        match (state, outcome) {
            (OperationState::Prepared | OperationState::InFlight, _) => Self::Pending,
            (OperationState::Reconciling, _) => Self::Unknown,
            _ if outcome_conflict => Self::Unknown,
            (OperationState::Resolved, Some(OperationOutcome::Succeeded)) => Self::Executed { ok: true },
            (OperationState::Resolved, Some(OperationOutcome::Failed))
                if effect != EffectStatus::Unknown =>
            {
                Self::Executed { ok: false }
            }
            (OperationState::Resolved, Some(OperationOutcome::Cancelled))
                if effect == EffectStatus::None =>
            {
                Self::Cancelled
            }
            (OperationState::Resolved, _) => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ItemKind {
    System,
    User,
    /// A cancelled attempt stays marked so it is never read as an executed action.
    Assistant { cancelled: bool },
    /// 由原始 Chat 回执核实，按当前请求回放到独立思考字段。
    AssistantReasoning,
    /// `args_ref` addresses the complete arguments in the execution ledger;
    /// `text` may be a bounded rendering of them.
    ToolCall { call_id: String, tool: String, args_ref: String, status: CallStatus },
    ToolResult { call_id: String, status: CallStatus },
    /// An event type this contract version does not interpret. Kept, never
    /// dropped, so a window cannot silently lose part of the raw record.
    Other { event_type: String, role: String },
}

/// 账本按 action_id 区分各次请求，provider 则用原始 id 配对。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeExchange {
    pub step_id: EntityId,
    pub request_id: EntityId,
    pub action_id: EntityId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NativeToolFact {
    pub exchange: NativeExchange,
    pub provider_id: String,
    pub name: String,
    pub is_error: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native_tool: Option<Box<NativeToolFact>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_request: Option<EntityId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    pub at: ItemRef,
    pub kind: ItemKind,
    pub text: String,
    /// Caller-supplied count; its measurement/estimator provenance belongs
    /// to the request seal, not to this raw event.
    pub tokens: u32,
}

/// A failed history read or window-log write. It must fail the window
/// operation: treating it as "no history" would cut a window from a silently
/// truncated record, and a failed append has an unknown outcome until the log
/// is read again.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
#[error("storage failed: {0}")]
pub struct StorageError(pub String);

/// Committed execution facts per call identity: every occurrence's seq and
/// status, in order, as one window observed them.
pub type CallStates = BTreeMap<String, Vec<(u64, CallStatus)>>;

/// The effective committed call facts of one window: its own complete
/// `call_states`, or the baseline its delta body folds to over its source
/// chain. Committed windows are immutable, so a durable source may reuse an
/// earlier comparison against the same window identity instead of comparing
/// every call again.
#[derive(Clone, Copy)]
pub struct CallBaseline<'a> {
    window: EntityId,
    generation: u64,
    states: &'a CallStates,
}

impl<'a> CallBaseline<'a> {
    pub(crate) fn new(window: EntityId, generation: u64, states: &'a CallStates) -> Self {
        Self { window, generation, states }
    }

    pub fn window(&self) -> EntityId {
        self.window
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn states(&self) -> &'a CallStates {
        self.states
    }
}

/// One call identity's ordered occurrences compared with its baseline.
#[derive(Default)]
pub(crate) struct CallComparison {
    observed: usize,
    has_call: bool,
    has_pending: bool,
    resolved: bool,
    changed: bool,
}

impl CallComparison {
    pub(crate) fn observe(&mut self, baseline: Option<&[(u64, CallStatus)]>, seq: u64,
        status: CallStatus, is_call: bool) {
        // X11 acknowledgement (`Unknown` -> `AcknowledgedUnknown`) records the
        // subject's decision in the live tail without changing the underlying
        // `OperationRecord` (`Reconciling / Unknown`), so it must not force
        // rehydration of an already-compacted pointer range. Any definite E1
        // transition (or a new open case `AcknowledgedUnknown` -> `Unknown`)
        // still marks the call changed and triggers rehydration.
        let matched = match baseline.and_then(|states| states.get(self.observed)) {
            Some(&(base_seq, base_status)) if base_seq == seq => {
                base_status == status
                    || (base_status == CallStatus::Unknown
                        && status == CallStatus::AcknowledgedUnknown)
            }
            _ => false,
        };
        self.changed |= !matched;
        self.observed += 1;
        self.has_call |= is_call;
        self.has_pending |= status.requires_verbatim();
        self.resolved |= status.is_resolved();
    }

    /// A call needs its raw unit back when its facts moved since the window
    /// was cut, or when it is still actively pending (`Pending`). Unchanged
    /// `Unknown` and `AcknowledgedUnknown` calls that were compacted into
    /// pointers stay compacted until their ledger status transitions.
    pub(crate) fn requires_restore(&self, baseline: Option<&[(u64, CallStatus)]>) -> bool {
        self.changed || (self.has_call && self.has_pending && !self.resolved)
            || baseline.is_none_or(|states| states.len() != self.observed)
    }
}

fn call_fact(item: &HistoryItem) -> Option<(&str, CallStatus, bool)> {
    match &item.kind {
        ItemKind::ToolCall { call_id, status, .. } => Some((call_id.as_str(), *status, true)),
        ItemKind::ToolResult { call_id, status } => Some((call_id.as_str(), *status, false)),
        _ => None,
    }
}

/// Call identities requiring restore, over complete call metadata. Borrows
/// identities and keeps one accumulator per identity rather than rebuilding
/// every baseline vector.
pub(crate) fn calls_requiring_restore<'a>(items: &'a [HistoryItem], baseline: &CallStates) -> HashSet<&'a str> {
    let mut comparisons: HashMap<&str, CallComparison> = HashMap::new();
    for item in items {
        let Some((call_id, status, is_call)) = call_fact(item) else { continue };
        comparisons.entry(call_id).or_default()
            .observe(baseline.get(call_id).map(Vec::as_slice), item.at.seq, status, is_call);
    }
    comparisons.into_iter()
        .filter(|(call_id, comparison)| comparison.requires_restore(baseline.get(*call_id).map(Vec::as_slice)))
        .map(|(call_id, _)| call_id).collect()
}

/// Exact restore spans over complete call metadata: the seq span of every
/// call unit that holds an occurrence of a call requiring restore.
pub(crate) fn restore_spans(items: &[HistoryItem], baseline: &CallStates) -> Vec<(u64, u64)> {
    let changed = calls_requiring_restore(items, baseline);
    units(items).into_iter().filter_map(|unit| {
        let slice = &items[unit];
        let (first, last) = (slice.first()?, slice.last()?);
        slice.iter().any(|item| call_fact(item).is_some_and(|(id, ..)| changed.contains(id)))
            .then_some((first.at.seq, last.at.seq))
    }).collect()
}

/// Read access to raw history, independent of any policy plugin being alive.
pub trait HistorySource: Send + Sync {
    /// Items with `from <= seq <= to`, in order.
    fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError>;
    fn read_event(&self, event_id: EntityId) -> Result<Option<HistoryItem>, StorageError>;
    fn leaf_seq(&self) -> Result<Option<u64>, StorageError>;
    /// Call metadata through a fixed raw boundary. Text/tokens are not used
    /// here: durable adapters may maintain an incremental execution index.
    /// The default keeps third-party history sources correct without an index.
    fn call_items(&self, through: u64) -> Result<Vec<HistoryItem>, StorageError> {
        Ok(self.read_range(0, through)?.into_iter().filter(|item|
            matches!(item.kind, ItemKind::ToolCall { .. } | ItemKind::ToolResult { .. })
        ).collect())
    }
    /// Seq spans, ascending, of the indivisible call units through `through`
    /// that hold an occurrence of a call whose facts differ from `baseline`
    /// or that is still unresolved. An implementation must return exactly
    /// what this default returns; a durable adapter may answer from an
    /// incremental index instead of reading every call again.
    fn call_restore_spans(&self, through: u64, baseline: CallBaseline<'_>)
        -> Result<Vec<(u64, u64)>, StorageError> {
        Ok(restore_spans(&self.call_items(through)?, baseline.states()))
    }
}

/// In-process append-only history used until the durable ledger adapter lands.
#[derive(Default)]
pub struct MemoryHistory {
    items: RwLock<Vec<HistoryItem>>,
}

impl MemoryHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Append one raw event with the next sequence number.
    pub fn append(&self, kind: ItemKind, text: impl Into<String>, tokens: u32) -> ItemRef {
        let mut items = self.items.write();
        let at = ItemRef { seq: items.len() as u64, event_id: EntityId::new() };
        items.push(HistoryItem {
            at,
            kind,
            text: text.into(),
            tokens,
            native_tool: None,
            assistant_request: None,
            operation_id: None,
        });
        at
    }

    pub fn snapshot(&self) -> Vec<HistoryItem> {
        self.items.read().clone()
    }

    #[cfg(test)]
    pub fn set_call_status(&self, call_id: &str, next: CallStatus) {
        for item in self.items.write().iter_mut() {
            match &mut item.kind {
                ItemKind::ToolCall { call_id: id, status, .. }
                | ItemKind::ToolResult { call_id: id, status } if id == call_id => *status = next,
                _ => {}
            }
        }
    }
}

impl HistorySource for MemoryHistory {
    fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
        let items = self.items.read();
        let end = (to.saturating_add(1)).min(items.len() as u64) as usize;
        let start = (from as usize).min(end);
        Ok(items[start..end].to_vec())
    }

    fn read_event(&self, event_id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
        Ok(self.items.read().iter().find(|i| i.at.event_id == event_id).cloned())
    }

    fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
        Ok(self.items.read().last().map(|i| i.at.seq))
    }
}

fn coalesce_index_spans(mut spans: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    spans.sort_unstable();
    let mut out: Vec<(usize, usize)> = Vec::with_capacity(spans.len());
    for (start, end) in spans {
        if let Some(last) = out.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
            continue;
        }
        out.push((start, end));
    }
    out
}

fn overlaps_any(spans: &[(usize, usize)], start: usize, end: usize) -> bool {
    let idx = spans.partition_point(|(_, span_end)| *span_end < start);
    spans.get(idx).is_some_and(|(span_start, _)| *span_start <= end)
}

#[derive(Default)]
struct CallSpanInfo {
    first_call: Option<usize>,
    last_result: Option<usize>,
    resolved: bool,
    has_pending: bool,
    has_unknown: bool,
    positions: Vec<usize>,
}

/// Split items into indivisible units without transitive span amplification:
///
/// - Actively `Pending` calls keep their own `[ToolCall .. ToolResult]` unit
///   intact and mandatory.
/// - `Unknown` calls keep their own span unless they cross a `Pending` call.
/// - Resolved (`Executed` / `Cancelled`) and `AcknowledgedUnknown` calls keep
///   their `[ToolCall .. ToolResult]` unit intact ONLY when it does not cross
///   an interior `Pending` or `Unknown` call; otherwise the outer resolved
///   delegation is decoupled so interleaved ordinary chat and the resolved
///   delegation stay compressible rather than being pinned as `mandatory`.
pub fn units(items: &[HistoryItem]) -> Vec<Range<usize>> {
    let mut calls: HashMap<&str, CallSpanInfo> = HashMap::new();
    for (i, item) in items.iter().enumerate() {
        match &item.kind {
            ItemKind::ToolCall { call_id, status, .. } => {
                let info = calls.entry(call_id.as_str()).or_default();
                info.first_call.get_or_insert(i);
                info.resolved |= status.is_resolved();
                info.has_pending |= status.requires_verbatim();
                info.has_unknown |= matches!(status, CallStatus::Unknown);
                info.positions.push(i);
            }
            ItemKind::ToolResult { call_id, status } => {
                let info = calls.entry(call_id.as_str()).or_default();
                info.last_result = Some(i);
                info.resolved |= status.is_resolved();
                info.has_pending |= status.requires_verbatim();
                info.has_unknown |= matches!(status, CallStatus::Unknown);
                info.positions.push(i);
            }
            _ => {}
        }
    }

    let mut tier1_barriers = Vec::new();
    let mut tier1_spans = Vec::new();
    let mut tier2_calls = Vec::new();
    let mut tier3_spans = Vec::new();

    for info in calls.values() {
        let Some(first) = info.first_call else { continue };
        let multi = info.last_result.filter(|&last| last > first).map(|last| (first, last));
        if !info.resolved && info.has_pending {
            if let Some(span) = multi {
                tier1_spans.push(span);
                tier1_barriers.push(span);
            }
            for &pos in &info.positions {
                tier1_barriers.push((pos, pos));
            }
        } else if !info.resolved && info.has_unknown {
            tier2_calls.push((multi, &info.positions));
        } else if let Some(span) = multi {
            tier3_spans.push(span);
        }
    }

    let t1_barriers = coalesce_index_spans(tier1_barriers);
    let mut t12_barriers = t1_barriers.clone();
    let mut kept_spans = tier1_spans;

    for (multi, positions) in tier2_calls {
        if let Some((start, end)) = multi
            && !overlaps_any(&t1_barriers, start, end)
        {
            kept_spans.push((start, end));
            t12_barriers.push((start, end));
        }
        for &pos in positions {
            t12_barriers.push((pos, pos));
        }
    }
    let t12_barriers = coalesce_index_spans(t12_barriers);

    for (start, end) in tier3_spans {
        if !overlaps_any(&t12_barriers, start, end) {
            kept_spans.push((start, end));
        }
    }

    let merged = coalesce_index_spans(kept_spans);
    let mut out = Vec::with_capacity(items.len());
    let mut span_idx = 0;
    let mut i = 0;
    while i < items.len() {
        if let Some(&(start, end)) = merged.get(span_idx)
            && i == start
        {
            out.push(start..end + 1);
            i = end + 1;
            span_idx += 1;
        } else {
            out.push(i..i + 1);
            i += 1;
        }
    }
    out
}

/// Calls that are still actively executing (`Pending`) and must therefore be
/// retained verbatim as whole units during compaction.
pub fn unresolved_calls(items: &[HistoryItem]) -> HashSet<String> {
    let mut resolved = HashSet::new();
    let mut has_call = HashSet::new();
    let mut has_pending = HashSet::new();
    for item in items {
        match &item.kind {
            ItemKind::ToolCall { call_id, status, .. } => {
                has_call.insert(call_id.as_str());
                if status.is_resolved() {
                    resolved.insert(call_id.as_str());
                }
                if status.requires_verbatim() {
                    has_pending.insert(call_id.as_str());
                }
            }
            ItemKind::ToolResult { call_id, status } => {
                if status.is_resolved() {
                    resolved.insert(call_id.as_str());
                }
                if status.requires_verbatim() {
                    has_pending.insert(call_id.as_str());
                }
            }
            _ => {}
        }
    }
    has_call
        .into_iter()
        .filter(|id| has_pending.contains(id) && !resolved.contains(id))
        .map(str::to_owned)
        .collect()
}

/// Configurable hygiene bounds for compacted range pointers.
///
/// Strategies (rollover, budget, snap) supply their own configuration rather
/// than hardcoding one fixed truncation rule in the kernel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PointerHygieneConfig {
    /// Maximum newest unacknowledged `Unknown` call references listed inline
    /// in one compacted pointer note. Older overflow stays summarized by count
    /// and seq span so recent unresolved unknowns are never buried.
    pub max_unknown_refs: usize,
    /// Report a separate archived count for `CallStatus::AcknowledgedUnknown`
    /// calls in the compacted slice without mixing them into unresolved
    /// unknowns.
    pub show_acknowledged_count: bool,
    /// Maximum newest E1-confirmed outbound publication calls (`send_*` with
    /// `CallStatus::Executed { ok: true }`) summarized compactly in the pointer
    /// note so compaction never hides already-sent replies.
    pub max_confirmed_publications: usize,
}

impl Default for PointerHygieneConfig {
    fn default() -> Self {
        Self {
            max_unknown_refs: 8,
            show_acknowledged_count: true,
            max_confirmed_publications: 6,
        }
    }
}

/// Compact, recoverable pointer suffix describing:
/// 1. The newest unacknowledged `CallStatus::Unknown` calls inside a compacted
///    slice (with explicit older-overflow seq span so recent unknowns are not
///    hidden behind ancient ones),
/// 2. A separate count of explicitly acknowledged-unknown (X11) calls archived
///    in the slice (never presented as resolved), and
/// 3. A compact, bounded summary of recently confirmed outbound publication
///    calls (`send_*` with durable `CallStatus::Executed { ok: true }`) so the
///    subject retains visibility of already-sent messages across compaction.
///
/// Returns `None` when none of these sections are present.
pub fn unknown_call_pointer_suffix(items: &[HistoryItem]) -> Option<String> {
    compaction_pointer_hygiene_suffix(items, &PointerHygieneConfig::default())
}

fn compact_preview(raw: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut prev_space = false;
    let mut count = 0usize;
    for ch in raw.trim().chars() {
        let ch = if ch.is_whitespace() { ' ' } else { ch };
        if ch == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

fn summarize_confirmed_send(tool: &str, text: &str, seq: u64) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(text)
        && let Some(obj) = value.as_object()
    {
        let audience = obj
            .get("audience")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("target");
        let target_id = obj
            .get("id")
            .and_then(serde_json::Value::as_str)
            .or_else(|| obj.get("target_id").and_then(serde_json::Value::as_str))
            .unwrap_or("-");
        let body = obj
            .get("text")
            .and_then(serde_json::Value::as_str)
            .or_else(|| obj.get("content").and_then(serde_json::Value::as_str))
            .unwrap_or("");
        let has_image = obj
            .get("image")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let hash_input = if body.is_empty() { text } else { body };
        let hash_hex = blake3::hash(hash_input.as_bytes()).to_hex();
        let short_hash: String = hash_hex.as_str().chars().take(8).collect();
        let preview = compact_preview(body, 48);
        let img_tag = if has_image { " +image" } else { "" };
        if preview.is_empty() {
            return format!(
                "{tool} target={audience}:{target_id} hash={short_hash} seq={seq} status=Confirmed{img_tag}"
            );
        }
        return format!(
            "{tool} target={audience}:{target_id} hash={short_hash} seq={seq} status=Confirmed{img_tag} preview=\"{preview}\""
        );
    }
    let hash_hex = blake3::hash(text.as_bytes()).to_hex();
    let short_hash: String = hash_hex.as_str().chars().take(8).collect();
    format!("{tool} hash={short_hash} seq={seq} status=Confirmed")
}

/// Configurable version of [`unknown_call_pointer_suffix`].
pub fn compaction_pointer_hygiene_suffix(
    items: &[HistoryItem],
    config: &PointerHygieneConfig,
) -> Option<String> {
    let mut resolved_or_pending = HashSet::new();
    let mut acknowledged_ids = HashSet::new();
    let mut tool_names: HashMap<&str, &str> = HashMap::new();
    for item in items {
        match &item.kind {
            ItemKind::ToolCall { call_id, tool, status, .. } => {
                if !tool.is_empty() {
                    tool_names.insert(call_id.as_str(), tool.as_str());
                }
                if status.is_resolved() || status.requires_verbatim() {
                    resolved_or_pending.insert(call_id.as_str());
                } else if *status == CallStatus::AcknowledgedUnknown {
                    acknowledged_ids.insert(call_id.as_str());
                }
            }
            ItemKind::ToolResult { call_id, status } => {
                if status.is_resolved() || status.requires_verbatim() {
                    resolved_or_pending.insert(call_id.as_str());
                } else if *status == CallStatus::AcknowledgedUnknown {
                    acknowledged_ids.insert(call_id.as_str());
                }
            }
            _ => {}
        }
    }

    let mut seen_unknown = HashSet::new();
    let mut unknown_refs: Vec<(&str, Option<&str>, Option<&str>, u64)> = Vec::new();
    for item in items {
        let call_id = match &item.kind {
            ItemKind::ToolCall { call_id, status: CallStatus::Unknown, .. }
            | ItemKind::ToolResult { call_id, status: CallStatus::Unknown } => call_id.as_str(),
            _ => continue,
        };
        if resolved_or_pending.contains(call_id)
            || acknowledged_ids.contains(call_id)
            || !seen_unknown.insert(call_id)
        {
            continue;
        }
        unknown_refs.push((
            call_id,
            tool_names.get(call_id).copied(),
            item.operation_id.as_deref(),
            item.at.seq,
        ));
    }

    let ack_count = acknowledged_ids
        .iter()
        .filter(|id| !resolved_or_pending.contains(**id))
        .count();

    let mut confirmed_sends: Vec<String> = Vec::new();
    if config.max_confirmed_publications > 0 {
        let mut seen_sent = HashSet::new();
        for item in items {
            if let ItemKind::ToolCall {
                call_id,
                tool,
                status: CallStatus::Executed { ok: true },
                ..
            } = &item.kind
                && tool.starts_with("send_")
                && seen_sent.insert(call_id.as_str())
            {
                confirmed_sends.push(summarize_confirmed_send(tool, &item.text, item.at.seq));
            }
        }
    }

    let mut sections = Vec::new();

    if !unknown_refs.is_empty() {
        let total = unknown_refs.len();
        let skip = total.saturating_sub(config.max_unknown_refs);
        let mut parts: Vec<String> = Vec::new();
        if skip > 0 {
            let oldest_seq = unknown_refs[0].3;
            let cutoff_seq = unknown_refs[skip - 1].3;
            parts.push(format!(
                "+{skip} older unresolved unknown call(s) in seq {oldest_seq}..={cutoff_seq}"
            ));
        }
        for (call_id, tool, op_id, seq) in unknown_refs.into_iter().skip(skip) {
            let mut entry = format!("call_id={call_id}");
            if let Some(tool) = tool {
                entry.push_str(&format!(" tool={tool}"));
            }
            if let Some(op) = op_id {
                entry.push_str(&format!(" operation_id={op}"));
            }
            entry.push_str(&format!(" seq={seq} status=Unknown"));
            parts.push(entry);
        }
        sections.push(format!(
            "; unresolved unknown call(s) compacted to recoverable refs (showing newest): [{}]; inspect raw events via history tools and effect state via reconciliation docket/tools",
            parts.join(", ")
        ));
    }

    if config.show_acknowledged_count && ack_count > 0 {
        sections.push(format!(
            "; archived acknowledged-unknown call(s) in range: {ack_count} (effect stays Unknown in ledger, explicitly acknowledged)"
        ));
    }

    if !confirmed_sends.is_empty() {
        let total = confirmed_sends.len();
        let skip = total.saturating_sub(config.max_confirmed_publications);
        let mut parts = Vec::new();
        if skip > 0 {
            parts.push(format!("+{skip} older confirmed send(s)"));
        }
        parts.extend(confirmed_sends.into_iter().skip(skip));
        sections.push(format!(
            "; confirmed outbound publication(s) in range: [{}]",
            parts.join("; ")
        ));
    }

    if sections.is_empty() {
        None
    } else {
        Some(sections.concat())
    }
}

/// Whether a unit holds any actively pending call and must therefore stay verbatim.
pub fn unit_is_unfinished(items: &[HistoryItem], unresolved: &HashSet<String>) -> bool {
    items.iter().any(|item| match &item.kind {
        ItemKind::ToolCall { call_id, .. } | ItemKind::ToolResult { call_id, .. } => {
            unresolved.contains(call_id)
        }
        _ => false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ledger_status_never_reads_as_settled_while_uncertain() {
        use EffectStatus as E;
        use OperationOutcome as O;
        use OperationState as S;
        let status = |state, outcome, conflict, effect| CallStatus::from_operation(state, outcome, conflict, effect);
        assert_eq!(status(S::InFlight, None, false, E::Unknown), CallStatus::Pending);
        assert_eq!(status(S::Reconciling, Some(O::Succeeded), false, E::Complete), CallStatus::Unknown);
        assert_eq!(status(S::Resolved, Some(O::Succeeded), false, E::Complete), CallStatus::Executed { ok: true });
        assert_eq!(status(S::Resolved, Some(O::Succeeded), true, E::Complete), CallStatus::Unknown);
        assert_eq!(status(S::Resolved, Some(O::Failed), false, E::None), CallStatus::Executed { ok: false });
        assert_eq!(status(S::Resolved, Some(O::Failed), false, E::Unknown), CallStatus::Unknown);
        // Cancelled does not imply no effect.
        assert_eq!(status(S::Resolved, Some(O::Cancelled), false, E::None), CallStatus::Cancelled);
        assert_eq!(status(S::Resolved, Some(O::Cancelled), false, E::Partial), CallStatus::Unknown);
        assert_eq!(status(S::Resolved, Some(O::Interrupted), false, E::None), CallStatus::Unknown);
        assert_eq!(status(S::Resolved, None, false, E::None), CallStatus::Unknown);
    }

    #[test]
    fn units_decouples_pending_and_unknown_from_enclosing_resolved_delegation() {
        let history = MemoryHistory::new();
        history.append(ItemKind::System, "system", 20); // seq 0
        // Long resolved async delegation spanning seq 1..=11
        history.append(ItemKind::ToolCall {
            call_id: "deleg-1".into(),
            tool: "delegate".into(),
            args_ref: "args".into(),
            status: CallStatus::Executed { ok: true },
        }, "start long delegation", 40); // seq 1
        history.append(ItemKind::User, "chat before pending", 500); // seq 2
        history.append(ItemKind::Assistant { cancelled: false }, "reply before pending", 500); // seq 3
        // Small Pending call without ToolResult at seq 4
        history.append(ItemKind::ToolCall {
            call_id: "pending-small".into(),
            tool: "send_msg".into(),
            args_ref: "args".into(),
            status: CallStatus::Pending,
        }, "tiny pending call", 30); // seq 4
        history.append(ItemKind::User, "chat between", 500); // seq 5
        // Small Unknown call without ToolResult at seq 6
        history.append(ItemKind::ToolCall {
            call_id: "unknown-small".into(),
            tool: "send_msg".into(),
            args_ref: "args".into(),
            status: CallStatus::Unknown,
        }, "tiny unknown call", 30); // seq 6
        history.append(ItemKind::User, "chat after", 500); // seq 7
        // Pending call with its own ToolResult spanning seq 8..=9
        history.append(ItemKind::ToolCall {
            call_id: "pending-pair".into(),
            tool: "exec".into(),
            args_ref: "args".into(),
            status: CallStatus::Pending,
        }, "pair call", 30); // seq 8
        history.append(ItemKind::ToolResult {
            call_id: "pending-pair".into(),
            status: CallStatus::Pending,
        }, "pair intermediate", 30); // seq 9
        history.append(ItemKind::Assistant { cancelled: false }, "ordinary reply", 500); // seq 10
        history.append(ItemKind::ToolResult {
            call_id: "deleg-1".into(),
            status: CallStatus::Executed { ok: true },
        }, "delegation finished", 40); // seq 11
        // Independent resolved call pair after seq 11 stays whole (seq 12..=13).
        history.append(ItemKind::ToolCall {
            call_id: "clean-resolved".into(),
            tool: "read".into(),
            args_ref: "args".into(),
            status: CallStatus::Executed { ok: true },
        }, "read file", 20); // seq 12
        history.append(ItemKind::ToolResult {
            call_id: "clean-resolved".into(),
            status: CallStatus::Executed { ok: true },
        }, "file content", 20); // seq 13

        let items = history.snapshot();
        let u = units(&items);
        let unresolved = unresolved_calls(&items);
        assert!(unresolved.contains("pending-small"));
        assert!(unresolved.contains("pending-pair"));
        assert!(!unresolved.contains("unknown-small"));
        assert!(!unresolved.contains("deleg-1"));

        // Resolved delegation 1..=11 was decoupled rather than swallowing seq 2..10.
        assert!(u.contains(&(4..5)), "singleton pending call stays its own unit: {u:?}");
        assert!(u.contains(&(8..10)), "pending call with its own result stays whole: {u:?}");
        assert!(u.contains(&(12..14)), "unrelated resolved call pair stays whole: {u:?}");
        let mandatory_seqs: Vec<u64> = u.iter()
            .filter(|range| unit_is_unfinished(&items[(*range).clone()], &unresolved))
            .flat_map(|range| items[range.clone()].iter().map(|i| i.at.seq))
            .collect();
        assert_eq!(mandatory_seqs, vec![4, 8, 9],
            "only the active Pending units are mandatory; resolved delegation and ordinary chat stay compressible");
    }

    #[test]
    fn compaction_pointer_hygiene_prioritizes_newest_unknowns_separates_ack_and_summarizes_confirmed_sends() {
        let history = MemoryHistory::new();
        for i in 0..26u32 {
            history.append(
                ItemKind::ToolCall {
                    call_id: format!("unk-{i:02}"),
                    tool: if i % 2 == 0 { "task_bash_1".into() } else { "send_chat".into() },
                    args_ref: "args".into(),
                    status: CallStatus::Unknown,
                },
                "{}",
                10,
            );
        }
        history.append(
            ItemKind::ToolCall {
                call_id: "ack-01".into(),
                tool: "send_chat".into(),
                args_ref: "args".into(),
                status: CallStatus::AcknowledgedUnknown,
            },
            "{}",
            10,
        );
        history.append(
            ItemKind::ToolCall {
                call_id: "sent-ok-1".into(),
                tool: "send_chat_bot".into(),
                args_ref: "args".into(),
                status: CallStatus::Executed { ok: true },
            },
            r#"{"audience":"group","id":"room-alpha","text":"Summary report posted."}"#,
            20,
        );
        history.append(
            ItemKind::ToolCall {
                call_id: "sent-fail-1".into(),
                tool: "send_chat_bot".into(),
                args_ref: "args".into(),
                status: CallStatus::Executed { ok: false },
            },
            r#"{"audience":"group","id":"room-beta","text":"Failed attempt."}"#,
            20,
        );
        let items = history.snapshot();
        let suffix = compaction_pointer_hygiene_suffix(&items, &PointerHygieneConfig::default())
            .expect("hygiene suffix");
        // Keeps newest 8 unknowns (unk-18..=unk-25), summarizes older 18 with exact seq range.
        assert!(suffix.contains("+18 older unresolved unknown call(s) in seq 0..=17"), "{suffix}");
        assert!(suffix.contains("call_id=unk-25 tool=send_chat"), "{suffix}");
        assert!(suffix.contains("call_id=unk-18"), "{suffix}");
        assert!(!suffix.contains("call_id=unk-00"), "{suffix}");
        // AcknowledgedUnknown is strictly separated, never listed as unresolved.
        assert!(!suffix.contains("call_id=ack-01"), "{suffix}");
        assert!(suffix.contains("archived acknowledged-unknown call(s) in range: 1"), "{suffix}");
        // Only E1-confirmed send appears as confirmed; failed send does not.
        assert!(suffix.contains("target=group:room-alpha"), "{suffix}");
        assert!(suffix.contains("status=Confirmed"), "{suffix}");
        assert!(suffix.contains("Summary report posted."), "{suffix}");
        assert!(!suffix.contains("room-beta"), "{suffix}");

        // Pluggable toggles suppress optional sections cleanly.
        let minimal = compaction_pointer_hygiene_suffix(
            &items,
            &PointerHygieneConfig {
                max_unknown_refs: 2,
                show_acknowledged_count: false,
                max_confirmed_publications: 0,
            },
        )
        .expect("minimal suffix");
        assert!(minimal.contains("+24 older unresolved unknown call(s)"), "{minimal}");
        assert!(!minimal.contains("acknowledged-unknown"), "{minimal}");
        assert!(!minimal.contains("confirmed outbound publication"), "{minimal}");
    }
}
