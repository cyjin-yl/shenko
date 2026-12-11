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
/// window must never present Pending/Unknown/Cancelled as success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallStatus {
    Pending,
    Executed { ok: bool },
    Cancelled,
    Unknown,
}

impl CallStatus {
    pub fn is_resolved(self) -> bool {
        matches!(self, Self::Executed { .. } | Self::Cancelled)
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
    pub native_tool: Option<NativeToolFact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_request: Option<EntityId>,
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
    resolved: bool,
    changed: bool,
}

impl CallComparison {
    pub(crate) fn observe(&mut self, baseline: Option<&[(u64, CallStatus)]>, seq: u64,
        status: CallStatus, is_call: bool) {
        self.changed |= baseline.and_then(|states| states.get(self.observed)) != Some(&(seq, status));
        self.observed += 1;
        self.has_call |= is_call;
        self.resolved |= status.is_resolved();
    }

    /// A call needs its raw unit back when its facts moved since the window
    /// was cut, or when it is still unresolved.
    pub(crate) fn requires_restore(&self, baseline: Option<&[(u64, CallStatus)]>) -> bool {
        self.changed || (self.has_call && !self.resolved)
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
        items.push(HistoryItem { at, kind, text: text.into(), tokens, native_tool: None, assistant_request: None });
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

/// Split items into indivisible units: a tool call, its result and everything
/// interleaved between them form one unit, so no window cuts a call in half.
pub fn units(items: &[HistoryItem]) -> Vec<Range<usize>> {
    let mut result_at = HashMap::new();
    for (i, item) in items.iter().enumerate() {
        if let ItemKind::ToolResult { call_id, .. } = &item.kind {
            result_at.insert(call_id.as_str(), i);
        }
    }
    let mut out = Vec::new();
    let mut i = 0;
    while i < items.len() {
        let mut end = i;
        let mut j = i;
        while j <= end {
            if let ItemKind::ToolCall { call_id, .. } = &items[j].kind {
                if let Some(&r) = result_at.get(call_id.as_str()) {
                    end = end.max(r);
                }
            }
            j += 1;
        }
        out.push(i..end + 1);
        i = end + 1;
    }
    out
}

/// Calls whose outcome is not yet resolved by the execution ledger.
pub fn unresolved_calls(items: &[HistoryItem]) -> HashSet<String> {
    let mut resolved = HashSet::new();
    for item in items {
        match &item.kind {
            ItemKind::ToolResult { call_id, status } | ItemKind::ToolCall { call_id, status, .. }
                if status.is_resolved() =>
            {
                resolved.insert(call_id.clone());
            }
            _ => {}
        }
    }
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolCall { call_id, .. } if !resolved.contains(call_id) => Some(call_id.clone()),
            _ => None,
        })
        .collect()
}

/// Whether a unit holds any unresolved call and must therefore stay verbatim.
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
}
