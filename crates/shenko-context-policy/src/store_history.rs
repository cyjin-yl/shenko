//! Durable history and window chain over the session store (feature `store`).
//!
//! `StoreHistory` reads committed `session_events`; `StoreWindowLog` keeps the
//! committed window chain in `context_windows`.
//!
//! Versioned raw-session payload:
//! `event_type` is one of system / user / assistant / assistant_cancelled /
//! tool_call / tool_result; `data` is JSON `{text, call_id?, tool?, args_ref?,
//! operation_id?, intent_id?, v?}`; payload status claims are not read;
//! `v` above [`PAYLOAD_VERSION`] keeps the raw data as Other. A call or result
//! without execution evidence is Unknown, never success; one without `call_id` cannot be
//! paired and is kept as [`ItemKind::Other`]; any other event type is kept as
//! Other too. Non-JSON `data` becomes the text. Nothing is dropped.
//! When `operation_id` is present the execution ledger is authoritative:
//! a referenced call's status comes from its OperationRecord. Subject intent ids join
//! the real memory receipt or task/operation/T2 records of this branch.
//! A referenced operation that is missing, unparsable or unreadable as a
//! record reads as Unknown, never as the event's own claim.
use std::{collections::{BTreeMap, BTreeSet, HashMap, HashSet}, sync::Arc};
use parking_lot::Mutex;

use serde::{Deserialize, Serialize};
use shenko_store::{
    ContextWindowAppend, Store, StoredContextWindow, StoredDerivative, StoredSessionEvent, StoredWindowPage,
};
use shenko_store::finished_calls::{FinishedCall, FinishedCalls};
use shenko_store::known_reasoning::KnownReasoning;
use shenko_types::ids::{BranchId, EntityId};
use shenko_types::object::ObjectRef;

use crate::history::{
    CallBaseline, CallComparison, CallStatus, HistoryImage, HistoryItem, HistorySource, ItemKind, ItemRef, NativeExchange,
    NativeToolFact, StorageError, restore_spans,
};
use crate::notes::{
    MAX_NOTE_BYTES, NoteRevision, NoteSource, NotesError, NotesJournal, ReminderJournal,
    RolloverJournal,
};
use crate::RolloverRequest;
use crate::policy::{Derivative, WINDOW_BODY_VERSION, WindowEntry};
use crate::window::{CommittedWindow, WindowAppend, WindowLedger, WindowLog};

#[derive(Clone, Default, Serialize, Deserialize)]
struct Payload {
    /// Payload schema version; absent means the unversioned v1 shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    v: Option<u32>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    call_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args_ref: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    operation_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    intent_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_exchange: Option<NativeExchange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request_id: Option<EntityId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    is_error: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    inbox_event: Option<serde_json::Value>,
}

/// Highest session event payload version this reader interprets.
pub const PAYLOAD_VERSION: u32 = 1;

/// Raise this when `call_status` derives another outcome from the same facts:
/// the outcomes that earlier starts kept are then read again.
const OUTCOME_RULES: u32 = 1;
/// Raise this when `call_facts` keeps something else of the same row.
const CALL_PAGE_RULES: u32 = 1;
/// Calls read together, and kept together for the next start.
const CALL_PAGE: usize = 256;
/// Outcomes kept in one write: many while the index is rebuilt, fewer later.
const REBUILD_BATCH: usize = 4096;
const TAIL_BATCH: usize = 256;

/// Counter chosen by the caller; an estimate is not a measured tokenizer.
pub type TokenCounter = Arc<dyn Fn(&str) -> u32 + Send + Sync>;

/// Rebuildable per-subject metadata cache. Raw bodies are never retained;
/// restart/fork/replaced-store recovery derives it again from original rows.
#[derive(Default)]
pub struct HistoryProjectionCache {
    #[cfg(test)]
    outcomes_read: std::sync::atomic::AtomicUsize,
    inner: Mutex<ProjectionIndex>,
}

#[derive(Default)]
struct ProjectionIndex {
    binding: Option<(EntityId, EntityId)>,
    leaf: Option<u64>,
    revision: Option<u64>,
    calls: BTreeMap<u64, IndexedCall>,
    by_binding: HashMap<String, Vec<u64>>,
    /// Every call/result seq per call identity, ascending.
    by_call: HashMap<String, Vec<u64>>,
    /// Disjoint seq components (start -> end) of the multi-event call units
    /// through `leaf`, matching `history::units` exactly.
    spans: BTreeMap<u64, u64>,
    spans_dirty: bool,
    /// Identities whose status was refreshed since the last restore check.
    touched: HashSet<String>,
    restore: Option<RestoreState>,
    /// Final outcomes read since the last write to the store.
    unsaved: Vec<FinishedCall>,
    /// Full pages of calls that the store does not have yet.
    unsaved_pages: Vec<(i64, i64, Vec<u8>)>,
    #[cfg(test)]
    call_rows_scanned: usize,
    #[cfg(test)]
    restore_ids_evaluated: usize,
}

/// The identities requiring restore against one committed window, as of
/// `through`. Committed windows are immutable, so only refreshed identities
/// and later occurrences can move an identity into or out of the set.
struct RestoreState {
    window: (EntityId, u64, usize),
    through: u64,
    changed: BTreeSet<String>,
}

impl ProjectionIndex {
    /// Only a final outcome is kept: any other one may change without a
    /// change of the binding that the clock records.
    fn keep_outcome(&mut self, scope: EntityId, seq: i64, revision: u64, outcome: &Outcome) {
        if let (CallStatus::Executed { ok }, operation_id, task_kind) = outcome {
            self.unsaved.push(FinishedCall { session_id: scope, seq, revision, ok: *ok,
                operation_id: operation_id.clone(), task_kind: task_kind.clone() });
        }
    }

    /// Record one call/result occurrence.
    fn index_occurrence(&mut self, item: &HistoryItem) {
        let seq = item.at.seq;
        match &item.kind {
            ItemKind::ToolCall { call_id, .. } | ItemKind::ToolResult { call_id, .. } => {
                self.by_call.entry(call_id.clone()).or_default().push(seq);
                self.spans_dirty = true;
            }
            _ => {}
        }
    }

    fn ensure_spans(&mut self) {
        if !self.spans_dirty && self.touched.is_empty() {
            return;
        }
        self.spans.clear();
        let items: Vec<HistoryItem> = self.calls.values().map(|call| call.item.clone()).collect();
        for unit in crate::history::units(&items) {
            let first = items[unit.start].at.seq;
            let last = items[unit.end - 1].at.seq;
            if first < last {
                self.spans.insert(first, last);
            }
        }
        self.spans_dirty = false;
    }

    /// Restore spans through `index.leaf`, reusing the previous comparison
    /// against the same committed window: only refreshed identities and
    /// occurrences after the previous boundary are compared again.
    fn restore_spans(&mut self, through: u64, baseline: CallBaseline<'_>) -> Vec<(u64, u64)> {
        self.ensure_spans();
        let states = baseline.states();
        let key = (baseline.window(), baseline.generation(), states.len());
        let changed = match self.restore.take() {
            Some(state) if state.window == key && state.through <= through => {
                let mut ids: BTreeSet<String> = std::mem::take(&mut self.touched).into_iter().collect();
                let later = (state.through < through).then(|| self.calls.range(state.through + 1..=through));
                ids.extend(later.into_iter().flatten().filter_map(|(_, call)|
                    match &call.item.kind {
                        ItemKind::ToolCall { call_id, .. } | ItemKind::ToolResult { call_id, .. } => Some(call_id.clone()),
                        _ => None,
                    }));
                let mut changed = state.changed;
                for id in ids {
                    if self.requires_restore(&id, through, states) { changed.insert(id); } else { changed.remove(&id); }
                }
                changed
            }
            _ => {
                self.touched.clear();
                let ids: Vec<String> = self.by_call.keys().cloned().collect();
                ids.into_iter().filter(|id| self.requires_restore(id, through, states)).collect()
            }
        };
        let mut spans = BTreeSet::new();
        for id in &changed {
            for seq in self.by_call.get(id).into_iter().flatten().take_while(|seq| **seq <= through) {
                spans.insert(self.span_of_current(*seq));
            }
        }
        self.restore = Some(RestoreState { window: key, through, changed });
        spans.into_iter().collect()
    }

    fn span_of_current(&self, seq: u64) -> (u64, u64) {
        self.spans.range(..=seq).next_back().filter(|(_, end)| **end >= seq)
            .map_or((seq, seq), |(start, end)| (*start, *end))
    }

    #[cfg(test)]
    fn span_of(&mut self, seq: u64) -> (u64, u64) {
        self.ensure_spans();
        self.span_of_current(seq)
    }

    fn requires_restore(&mut self, call_id: &str, through: u64, baseline: &crate::history::CallStates) -> bool {
        #[cfg(test)]
        { self.restore_ids_evaluated += 1; }
        let base = baseline.get(call_id).map(Vec::as_slice);
        let mut comparison = CallComparison::default();
        let mut observed = false;
        for seq in self.by_call.get(call_id).into_iter().flatten().take_while(|seq| **seq <= through) {
            let Some(call) = self.calls.get(seq) else { continue };
            let (status, is_call) = match &call.item.kind {
                ItemKind::ToolCall { status, .. } => (*status, true),
                ItemKind::ToolResult { status, .. } => (*status, false),
                _ => continue,
            };
            comparison.observe(base, *seq, status, is_call);
            observed = true;
        }
        observed && comparison.requires_restore(base)
    }
}

/// Status, operation and native task kind of a call.
type Outcome = (CallStatus, Option<String>, Option<String>);

struct IndexedCall {
    scope: EntityId,
    payload: Payload,
    item: HistoryItem,
}

/// What the index holds of a call or result row besides its outcome. The rows
/// themselves carry whole results: reading them all after every start took
/// minutes on a slow disk.
#[derive(Serialize, Deserialize)]
struct CallFacts {
    seq: u64,
    event_id: EntityId,
    scope: EntityId,
    is_call: bool,
    /// The identity that pairs a call with its result.
    pair: String,
    payload: Payload,
    #[serde(skip_serializing_if = "Option::is_none")]
    conversation_key: Option<String>,
    readable_in_full: bool,
}

impl CallFacts {
    /// The identity whose changes can change the outcome, in the reading order
    /// of `call_status`. The provider's call id only pairs.
    fn binding(&self) -> Option<String> {
        self.payload.intent_id.as_ref().or(self.payload.operation_id.as_ref())
            .and_then(|id| id.parse::<EntityId>().ok()).map(|id| id.to_string())
    }

    fn indexed(self, outcome: Outcome) -> IndexedCall {
        let Self { seq, event_id, scope, is_call, pair, payload, conversation_key, readable_in_full } = self;
        let (status, operation_id, task_kind) = outcome;
        let native_tool = payload.native_exchange.map(|exchange| Box::new(NativeToolFact {
            task_kind, exchange, provider_id: payload.call_id.clone().unwrap_or_default(),
            name: payload.tool.clone().unwrap_or_default(), is_error: payload.is_error,
        }));
        let kind = if is_call {
            ItemKind::ToolCall { call_id: pair, tool: payload.tool.clone().unwrap_or_default(),
                args_ref: payload.args_ref.clone().unwrap_or_default(), status }
        } else { ItemKind::ToolResult { call_id: pair, status } };
        IndexedCall { scope, payload, item: HistoryItem {
            readable_in_full, images: Vec::new(), native_tool, assistant_request: None, operation_id, conversation_key,
            at: ItemRef { seq, event_id }, kind, text: String::new(), tokens: 0,
        } }
    }
}

impl IndexedCall {
    fn outcome(&self) -> Option<Outcome> {
        let (ItemKind::ToolCall { status, .. } | ItemKind::ToolResult { status, .. }) = &self.item.kind else { return None };
        Some((*status, self.item.operation_id.clone(),
            self.item.native_tool.as_ref().and_then(|fact| fact.task_kind.clone())))
    }
}

/// The inclusive range of rows of each session, in reading order.
fn session_ranges(rows: impl IntoIterator<Item = (EntityId, i64)>) -> Vec<(EntityId, i64, i64)> {
    let mut ranges: Vec<(EntityId, i64, i64)> = Vec::new();
    for (session_id, seq) in rows {
        match ranges.last_mut() {
            Some((scope, _, to)) if *scope == session_id => *to = seq,
            _ => ranges.push((session_id, seq, seq)),
        }
    }
    ranges
}

pub struct StoreHistory {
    store: Arc<Store>,
    session_id: EntityId,
    count: TokenCounter,
    native_reasoning: bool,
    cache: Arc<HistoryProjectionCache>,
}

impl StoreHistory {
    pub fn new(store: Arc<Store>, session_id: EntityId, count: TokenCounter) -> Self {
        Self::with_cache(store, session_id, count, Arc::new(HistoryProjectionCache::default()))
    }

    pub fn with_cache(store: Arc<Store>, session_id: EntityId, count: TokenCounter,
        cache: Arc<HistoryProjectionCache>) -> Self {
        Self { store, session_id, count, cache, native_reasoning: false }
    }

    /// 按当前投影读取已核实的纯思考。策略与模型由同一个单元取得文本和成本。
    pub fn with_native_reasoning(mut self, enabled: bool) -> Self {
        self.native_reasoning = enabled;
        self
    }

    /// 返回该分支截至投影叶子的执行依赖，包括祖先、可能需要恢复的压缩区间，
    /// 以及尚未写入执行证据的调用。共享索引可被准备线程推进到更晚的叶子。
    pub fn execution_bindings(&self, through: u64) -> Result<BTreeSet<String>, StorageError> {
        let mut index = self.cache.inner.lock();
        self.advance(&mut index, through)?;
        Ok(index.by_binding.iter()
            .filter(|(_, seqs)| seqs.first().is_some_and(|seq| *seq <= through))
            .map(|(binding, _)| binding.clone())
            .collect())
    }

    /// Bring the shared call index up to `through` and refresh the statuses
    /// whose bindings changed since the last read. A failed read can leave a
    /// page half-indexed (occurrences and unit components past `leaf`), so
    /// the whole index is dropped and the next read rebuilds it from rows.
    fn advance(&self, index: &mut ProjectionIndex, through: u64) -> Result<(), StorageError> {
        let result = self.advance_from_rows(index, through);
        if result.is_err() {
            *index = ProjectionIndex::default();
        }
        result
    }

    fn advance_from_rows(&self, index: &mut ProjectionIndex, through: u64) -> Result<(), StorageError> {
        // 同一次打开派生的独立只读连接共享缓存，重开则换代。
        crate::preparation::check_preparation()?;
        let binding = (self.store.capabilities.incarnation, self.session_id);
        if index.binding != Some(binding) {
            *index = ProjectionIndex { binding: Some(binding), ..Default::default() };
        }
        // Capture the watermark BEFORE reads. Changes racing these reads are
        // revisited on the next projection, never hidden by advancing after it.
        let (revision, changed) = self.store.context_execution_changes(index.revision).map_err(storage)?;
        if index.revision.is_some_and(|old| old > revision) {
            *index = ProjectionIndex { binding: Some(binding), ..Default::default() };
        }
        for binding in changed {
            crate::preparation::check_preparation()?;
            let sequences = index.by_binding.get(&binding).cloned().unwrap_or_default();
            for seq in sequences {
                if let Some(call) = index.calls.get(&seq) {
                    let scope = call.scope;
                    let outcome = self.call_status(scope, &call.payload)?;
                    index.keep_outcome(scope, i64::try_from(seq).map_err(storage)?, revision, &outcome);
                    let (current, op_id, task_kind) = outcome;
                    let Some(call) = index.calls.get_mut(&seq) else { continue };
                    if let Some(fact) = &mut call.item.native_tool { fact.task_kind = task_kind; }
                    call.item.operation_id = op_id;
                    match &mut call.item.kind {
                        ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status } => {
                            *status = current;
                            let call_id = call_id.clone();
                            index.touched.insert(call_id);
                            index.spans_dirty = true;
                        }
                        _ => {}
                    }
                }
            }
        }
        // A rebuild takes the final outcomes of earlier runs from the store.
        let rebuild = index.leaf.is_none();
        let mut from = index.leaf.map_or(0, |leaf| leaf.saturating_add(1));
        while from <= through {
            crate::preparation::check_preparation()?;
            let (calls, next_from) = self.call_facts(index, from, through, rebuild)?;
            let known = if rebuild {
                let ranges = session_ranges(calls.iter().filter_map(|call| Some((call.scope, i64::try_from(call.seq).ok()?))));
                let bindings: Vec<String> = calls.iter().filter_map(CallFacts::binding).collect();
                self.store.finished_calls(OUTCOME_RULES, &ranges, &bindings).map_err(storage)?
            } else { FinishedCalls::default() };
            for call in calls {
                let (seq, binding) = (i64::try_from(call.seq).map_err(storage)?, call.binding());
                let outcome = match known.get(call.scope, seq, binding.as_deref()) {
                    Some(call) => (CallStatus::Executed { ok: call.ok }, call.operation_id.clone(), call.task_kind.clone()),
                    None => {
                        let outcome = self.call_status(call.scope, &call.payload)?;
                        index.keep_outcome(call.scope, seq, revision, &outcome);
                        outcome
                    }
                };
                // operations 触发器会同时标记任务键和操作键。
                if let Some(binding) = binding {
                    index.by_binding.entry(binding).or_default().push(call.seq);
                }
                let call = call.indexed(outcome);
                index.index_occurrence(&call.item);
                index.calls.insert(call.item.at.seq, call);
            }
            // A busy store takes them with the next page.
            let more = rebuild && next_from.is_some();
            if index.unsaved.len() >= if more { REBUILD_BATCH } else { TAIL_BATCH }
                && self.store.remember_finished_calls(OUTCOME_RULES, &index.unsaved) { index.unsaved.clear(); }
            if index.unsaved_pages.len() >= if more { REBUILD_BATCH / CALL_PAGE } else { 1 }
                && self.store.remember_call_pages(CALL_PAGE_RULES, self.session_id, &index.unsaved_pages) {
                index.unsaved_pages.clear();
            }
            match next_from {
                Some(next) => {
                    from = next;
                    index.leaf = Some(from - 1);
                }
                None => {
                    index.leaf = Some(through);
                    break;
                }
            }
        }
        index.revision = Some(revision);
        Ok(())
    }

    /// One page of calls and results from `from`, and where the next one
    /// starts. A rebuild takes the full pages that an earlier start kept and
    /// keeps those that it had to read from the history.
    fn call_facts(&self, index: &mut ProjectionIndex, from: u64, through: u64, rebuild: bool)
        -> Result<(Vec<CallFacts>, Option<u64>), StorageError> {
        let (first, end) = (i64::try_from(from).map_err(storage)?, i64::try_from(through).map_err(storage)?);
        if rebuild && let Some((last, body)) = self.store.call_page(CALL_PAGE_RULES, self.session_id, first, end).map_err(storage)?
            && let Ok(calls) = serde_json::from_slice(&body) {
            let next = u64::try_from(last).map_err(storage)?.saturating_add(1);
            return Ok((calls, Some(next).filter(|next| *next <= through)));
        }
        // SQLite selects call/result rows over original ancestral segments.
        // Fixed bounds and a global row limit avoid loading ordinary bodies.
        let page = self.store.branch_history_call_page(self.session_id, first, end, CALL_PAGE).map_err(storage)?;
        let last = page.events.last().map(|event| event.seq).filter(|_| page.events.len() == CALL_PAGE);
        let mut calls = Vec::with_capacity(page.events.len());
        for event in page.events {
            #[cfg(test)]
            { index.call_rows_scanned += 1; }
            let scope = event.session_id;
            let mut payload = serde_json::from_str::<Payload>(&event.data).unwrap_or_default();
            let item = self.item_with(event, Some((CallStatus::Unknown, None, None)), &KnownReasoning::default())?;
            let (is_call, pair) = match item.kind {
                ItemKind::ToolCall { call_id, .. } => (true, call_id),
                ItemKind::ToolResult { call_id, .. } => (false, call_id),
                _ => continue,
            };
            payload.text = String::new();
            payload.evidence = None;
            payload.inbox_event = None;
            calls.push(CallFacts { seq: item.at.seq, event_id: item.at.event_id, scope, is_call, pair, payload,
                conversation_key: item.conversation_key, readable_in_full: item.readable_in_full });
        }
        if rebuild && let Some(last) = last {
            index.unsaved_pages.push((first, last, serde_json::to_vec(&calls).map_err(storage)?));
        }
        Ok((calls, page.next_from.map(u64::try_from).transpose().map_err(storage)?))
    }

    fn call_status(&self, scope: EntityId, payload: &Payload) -> Result<Outcome, StorageError> {
        #[cfg(test)]
        if payload.call_id.is_some() { self.cache.outcomes_read.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
        let op_id_of = |facts: &shenko_store::intents::SubjectCallEvidence| {
            facts
                .operation
                .as_ref()
                .map(|op| op.operation_id.to_string())
                .or_else(|| payload.operation_id.clone())
        };
        let resolution = |id, facts: &shenko_store::intents::SubjectCallEvidence| {
            let task_kind = facts.contract.strip_prefix("shenko.task/native/")
                .and_then(|contract| contract.rsplit_once('/'))
                .filter(|(kind, version)| facts.kind == "delegation" && !kind.is_empty() && version.parse::<u32>().is_ok())
                .map(|(kind, _)| kind.to_owned());
            (subject_status(id, facts), op_id_of(facts), task_kind)
        };
        if let Some(exchange) = &payload.native_exchange {
            // S1 同事务生成的决定回执有独立身份。分支视图在 fork 处截断。
            let id = EntityId::derived("shenko.native-decision-result.v1", exchange.action_id.0.as_bytes());
            if let Some(receipt) = self.store.branch_history_event(self.session_id, id).map_err(storage)? {
                let result: Payload = serde_json::from_str(&receipt.data).map_err(storage)?;
                if receipt.session_id == scope && receipt.event_type == "tool_result" && result.native_exchange.as_ref() == Some(exchange)
                    && result.call_id == payload.call_id && result.tool == payload.tool && result.intent_id == payload.intent_id
                    && let (Some(evidence), Some(failed)) = (result.evidence, result.is_error) {
                    if matches!(evidence["status"].as_str(), Some("blocked" | "undelivered")) {
                        return Ok((CallStatus::Executed { ok: false }, None, None));
                    }
                    if evidence["status"].as_str() == Some("unknown") {
                        if let Some(id) = payload.intent_id.as_deref().and_then(|s| s.parse::<EntityId>().ok())
                            && let Some(facts) = self.store.subject_call_evidence(self.session_id, id).map_err(storage)?
                        {
                            return Ok(resolution(id, &facts));
                        }
                        return Ok((CallStatus::Unknown, payload.operation_id.clone(), None));
                    }
                    return Ok((CallStatus::Executed { ok: !failed }, None, None));
                }
            }
        }
        Ok(match payload.intent_id.as_deref() {
            Some(id) => match id.parse::<EntityId>() {
                Ok(id) => self.store.subject_call_evidence(self.session_id, id).map_err(storage)?
                    .map_or_else(
                        || (CallStatus::Unknown, payload.operation_id.clone(), None),
                        |facts| resolution(id, &facts),
                    ),
                Err(_) => (CallStatus::Unknown, payload.operation_id.clone(), None),
            },
            None => match payload.operation_id.as_deref() {
                None => (CallStatus::Unknown, None, None),
                Some(id) => match id.parse::<EntityId>().ok().map(|id| self.store.get_operation(id)) {
                    Some(Ok(Some(op))) => (
                        CallStatus::from_operation(op.state, op.outcome, op.outcome_conflict, op.effect_status),
                        Some(op.operation_id.to_string()), None,
                    ),
                    _ => (CallStatus::Unknown, Some(id.to_owned()), None),
                },
            },
        })
    }

    // 只接受原始事件的结构化附件，不解释对话文字中的 URL、路径或摘要。
    fn images(&self, kind: &ItemKind, inbox: Option<&serde_json::Value>) -> Vec<HistoryImage> {
        use shenko_store::web_attachment::{MAX_WEB_ATTACHMENTS, WebAttachment};
        use shenko_types::channel::ChannelEnvelope;
        let Some(event) = inbox else { return Vec::new() };
        let Some(payload) = event.get("payload") else { return Vec::new() };
        let mut images = Vec::new();
        let mut add = |reference: WebAttachment| {
            if images.len() == MAX_WEB_ATTACHMENTS { return; }
            let store = self.store.clone();
            images.push(HistoryImage::new(reference.digest.clone(), reference.bytes,
                move |limit| store.web_attachment_prefix(&reference, limit).ok()));
        };
        if matches!(kind, ItemKind::User)
            && event.get("source").and_then(|v| v.as_str()) == Some(shenko_store::web_input::WEB_INPUT_SOURCE)
        {
            if let Some(refs) = payload.get("attachment_refs").and_then(|v| v.as_array()) {
                for value in refs.iter().take(MAX_WEB_ATTACHMENTS) {
                    if let Ok(reference) = WebAttachment::deserialize(value)
                        && reference.validate().is_ok() && reference.is_image() { add(reference); }
                }
            }
            return images;
        }
        let mut object = |o: ObjectRef| add(WebAttachment {
            digest: o.digest, bytes: o.bytes, name: String::new(), media_type: o.media_type,
        });
        match kind {
            ItemKind::User if payload.get("attachments").is_some() => {
                if let Ok(envelope) = ChannelEnvelope::deserialize(payload) {
                    for attachment in envelope.attachments.into_iter().take(MAX_WEB_ATTACHMENTS) {
                        let Some(original) = attachment.object else { continue };
                        if !attachment.perceived.is_empty() {
                            for image in attachment.perceived.into_iter().flat_map(|p| p.images).take(MAX_WEB_ATTACHMENTS) {
                                object(image);
                            }
                        } else if attachment.kind.eq_ignore_ascii_case("image")
                            || attachment.mime.as_deref().unwrap_or(&original.media_type).starts_with("image/") {
                            object(original);
                        }
                    }
                }
            }
            ItemKind::ToolResult { .. } => {
                if let Some(refs) = payload.pointer("/result/observation/images")
                    .or_else(|| payload.pointer("/result/images")).and_then(|v| v.as_array()) {
                    for value in refs.iter().take(MAX_WEB_ATTACHMENTS) {
                        if let Ok(image) = ObjectRef::deserialize(value) { object(image); }
                    }
                }
            }
            _ => {}
        }
        images
    }

    fn item(&self, event: StoredSessionEvent) -> Result<HistoryItem, StorageError> {
        self.item_with(event, None, &KnownReasoning::default())
    }

    fn item_with(&self, event: StoredSessionEvent, outcome: Option<Outcome>, known: &KnownReasoning)
        -> Result<HistoryItem, StorageError> {
        crate::preparation::check_preparation()?;
        let seq = u64::try_from(event.seq)
            .map_err(|_| StorageError(format!("event {} has negative seq", event.event_id)))?;
        let readable_in_full = event.readable_in_full();
        if event.event_type == "runtime_error" {
            let text = runtime_error_projection(&event.data);
            let tokens = (self.count)(&text);
            return Ok(HistoryItem {
                readable_in_full,
                images: Vec::new(),
                native_tool: None,
                assistant_request: None,
                operation_id: None,
                conversation_key: None,
                at: ItemRef { seq, event_id: event.event_id },
                kind: ItemKind::Other { event_type: event.event_type, role: event.role },
                text,
                tokens,
            });
        }
        let payload = serde_json::from_str::<Payload>(&event.data)
            .unwrap_or_else(|_| Payload { text: event.data.clone(), ..Payload::default() });
        // A newer payload shape is not guessed at with this reader: keep the
        // raw data verbatim under a versioned Other kind.
        if let Some(v) = payload.v.filter(|v| *v > PAYLOAD_VERSION) {
            return Ok(HistoryItem {
                readable_in_full,
                images: Vec::new(),
                native_tool: None, assistant_request: None, operation_id: None,
                conversation_key: None,
                at: ItemRef { seq, event_id: event.event_id },
                kind: ItemKind::Other { event_type: format!("{}@v{v}", event.event_type), role: event.role },
                tokens: (self.count)(&event.data),
                text: event.data,
            });
        }
        let (call_status, operation_id, task_kind) = match outcome {
            Some(outcome) => outcome,
            None => self.call_status(event.session_id, &payload)?,
        };
        let reasoning = if self.native_reasoning && event.event_type == "assistant" {
            self.store.historical_reasoning_only(&event, &payload.text, known).map_err(storage)?
        } else { None };
        let native_tool = if let Some(exchange) = payload.native_exchange {
            let id = payload.call_id.as_deref().ok_or_else(|| storage("native call lacks provider id"))?;
            let name = payload.tool.as_deref().ok_or_else(|| storage("native call lacks tool name"))?;
            let call = shenko_types::output::ProviderToolCall { id: id.into(), name: name.into(), arguments: String::new() };
            let is_call = event.event_type == "tool_call";
            if id.trim().is_empty() || exchange.action_id != call.action_id(exchange.request_id)
                || payload.intent_id.as_deref().and_then(|s| s.parse().ok()) != Some(exchange.action_id)
                || (is_call && event.event_id != EntityId::derived("shenko.native-call-fact.v1", exchange.action_id.0.as_bytes()))
                || (!is_call && (event.event_type != "tool_result" || payload.is_error.is_none() || payload.evidence.is_none())) {
                return Err(storage("native history fact differs from its call identity"));
            }
            Some(Box::new(NativeToolFact { task_kind, exchange, provider_id: call.id, name: call.name, is_error: payload.is_error }))
        } else { None };
        let assistant_request = (event.event_type == "assistant").then_some(payload.request_id).flatten();
        let pair_id = native_tool.as_ref().map(|fact| fact.exchange.action_id.to_string()).or(payload.call_id);
        let kind = match (event.event_type.as_str(), pair_id) {
            ("system", _) => ItemKind::System,
            ("user", _) => ItemKind::User,
            ("assistant", _) => ItemKind::Assistant { cancelled: false },
            ("assistant_cancelled", _) => ItemKind::Assistant { cancelled: true },
            ("tool_call", Some(call_id)) => ItemKind::ToolCall {
                call_id,
                tool: payload.tool.unwrap_or_default(),
                args_ref: payload.args_ref.unwrap_or_default(),
                status: call_status,
            },
            ("tool_result", Some(call_id)) => ItemKind::ToolResult { call_id, status: call_status },
            (other, _) => ItemKind::Other { event_type: other.to_owned(), role: event.role },
        };
        let operation_id = matches!(kind, ItemKind::ToolCall { .. } | ItemKind::ToolResult { .. })
            .then_some(operation_id)
            .flatten();
        let text = match (&kind, &native_tool, payload.evidence) {
            (ItemKind::Other { .. }, _, _) => event.data,
            (ItemKind::ToolResult { .. }, Some(_), Some(receipt)) => receipt.to_string(),
            _ => payload.text,
        };
        let (kind, text) = match reasoning {
            Some(reasoning) => (ItemKind::AssistantReasoning, reasoning),
            None => (kind, text),
        };
        let conversation_key = match &kind {
            ItemKind::User => payload
                .inbox_event
                .as_ref()
                .and_then(crate::history::conversation_key_for_inbox_json),
            ItemKind::ToolCall { tool, .. } => {
                crate::history::conversation_key_for_send_call(tool, &text)
            }
            _ => None,
        };
        let tokens = (self.count)(&text);
        Ok(HistoryItem {
            images: self.images(&kind, payload.inbox_event.as_ref()),
            readable_in_full, native_tool, assistant_request, operation_id, conversation_key,
            at: ItemRef { seq, event_id: event.event_id },
            kind,
            text,
            tokens,
        })
    }
}

/// A retry journal is evidence for the subject, not an unbounded copy of its
/// own failure loop in every later request. Keep the stable identity, kind,
/// step, digest and a bounded latest message; the committed raw row remains
/// available through the history tools. Consecutive facts are folded again by
/// the subject projection, so even their count cannot grow the live tail.
fn runtime_error_projection(data: &str) -> String {
    const KIND_CHARS: usize = 64;
    const DIGEST_CHARS: usize = 128;
    const OCCURRED_AT_CHARS: usize = 64;
    const MESSAGE_CHARS: usize = 160;
    let value: serde_json::Value = serde_json::from_str(data).unwrap_or(serde_json::Value::Null);
    let field = |key: &str| value.get(key).and_then(serde_json::Value::as_str).unwrap_or("unknown");
    let kind: String = field("kind").chars().take(KIND_CHARS).collect();
    let digest: String = field("error_digest").chars().take(DIGEST_CHARS).collect();
    let occurred_at: String = field("occurred_at").chars().take(OCCURRED_AT_CHARS).collect();
    let step_no = value.get("step_no").and_then(serde_json::Value::as_u64);
    let message = field("message");
    let mut bounded = String::new();
    for (index, c) in message.chars().enumerate() {
        if index == MESSAGE_CHARS {
            bounded.push_str("… [message truncated; read the raw runtime_error event]");
            break;
        }
        bounded.push(c);
    }
    format!(
        "[runtime_error kind={kind} step={step_no:?} occurred_at={occurred_at} digest={digest}]\n{bounded}"
    )
}

fn subject_status(id: EntityId, facts: &shenko_store::intents::SubjectCallEvidence) -> CallStatus {
    match recorded_status(id, facts) {
        // A fork never transfers pending execution: a delegated call of an
        // ancestor branch gets no answer any more. As Pending it would stay
        // verbatim in every later window and be waited for.
        CallStatus::Pending if facts.kind == "delegation" && !facts.in_active_branch => CallStatus::Unknown,
        status => status,
    }
}

fn recorded_status(id: EntityId, facts: &shenko_store::intents::SubjectCallEvidence) -> CallStatus {
    // A refused publication was blocked while still `ready`: it never armed,
    // so nothing was sent. Calling that Unknown told the subject "maybe sent"
    // about a reply that certainly was not.
    if facts.kind == "publication" && facts.dispatch_state == "blocked" {
        return CallStatus::Executed { ok: false };
    }
    // An ancestor branch's `ready` publication that never armed will never be
    // armed after a fork (`ready_publications` and `publication_admission`
    // intentionally exclude non-active branches).
    if facts.kind == "publication"
        && !facts.in_active_branch
        && facts.dispatch_state == "ready"
        && facts.operation.is_none()
        && !facts.has_any_operation
    {
        return CallStatus::Executed { ok: false };
    }
    // Isolated/failed or unbound local memory intents have no external effect
    // uncertainty: deterministic failure rather than Unknown.
    if facts.kind == "memory" {
        if facts.dispatch_state == "blocked" || facts.memory_state.as_deref() == Some("failed") {
            return CallStatus::Executed { ok: false };
        }
        return match (facts.dispatch_state.as_str(), facts.memory_state.as_deref()) {
            ("settled", Some("committed")) => CallStatus::Executed { ok: true },
            (_, Some("accepted")) => CallStatus::Pending,
            _ => CallStatus::Unknown,
        };
    }
    // Deterministic local non-delivery (`DialogueOutcome::Late`) and unbound
    // capability refusals (`blocked` policy/dialogue) carry no external
    // side-effect uncertainty; historical pre-dispatch-ledger rows stay Unknown.
    if facts.operation.is_none() && !facts.has_any_operation {
        let is_historical = facts.result_ref.as_deref().is_some_and(|r| {
            r.starts_with("pre-dispatch-ledger:") || r.starts_with("imported:")
        });
        if !is_historical {
            if facts.kind == "policy" && facts.dispatch_state == "blocked" {
                return CallStatus::Executed { ok: false };
            }
            if facts.kind == "dialogue"
                && (matches!(facts.dispatch_state.as_str(), "blocked" | "undelivered")
                    || (facts.dispatch_state == "unknown"
                        && facts.contract == shenko_store::child::CHILD_DIALOGUE_CONTRACT))
            {
                return CallStatus::Executed { ok: false };
            }
        }
    }
    // X11: an explicitly acknowledged unknown external effect exits mandatory
    // retention as `AcknowledgedUnknown` without rewriting `OperationRecord`.
    // If definite E1 evidence later resolves the operation with definite
    // effect (`Complete` or `None`), project that terminal truth directly
    // instead of keeping it stuck in `Unknown` or `Pending`.
    if facts.dispatch_state == "acknowledged" {
        if let Some(operation) = &facts.operation
            && operation.task_id == id
        {
            let op_status = CallStatus::from_operation(
                operation.state,
                operation.outcome,
                operation.outcome_conflict,
                operation.effect_status,
            );
            let definite_effect = matches!(
                operation.effect_status,
                shenko_types::operation::EffectStatus::Complete
                    | shenko_types::operation::EffectStatus::None
            );
            if op_status.is_resolved() && definite_effect {
                if facts.kind == "publication" {
                    return op_status;
                }
                if facts.kind == "delegation"
                    && (!facts.in_active_branch
                        || (facts.task_state.as_deref() == Some("terminal")
                            && facts.task_result.as_ref().is_some_and(|result| {
                                result.task_id == id
                                    && result.operation_id == operation.operation_id
                                    && Some(result.task_revision.0) == facts.task_revision
                            })))
                {
                    return op_status;
                }
            }
            if op_status == CallStatus::Unknown
                && facts.latest_reconciliation_state.as_deref() == Some("acknowledged_unknown")
            {
                return CallStatus::AcknowledgedUnknown;
            }
        } else {
            return CallStatus::Unknown;
        }
    }
    // Ancestor-branch calls never settle after a fork; when their armed
    // operation already reached a resolved E1 outcome, project that terminal
    // status directly instead of leaving them Pending or Unknown.
    if matches!(facts.kind.as_str(), "publication" | "delegation")
        && !facts.in_active_branch
        && let Some(operation) = &facts.operation
        && operation.task_id == id
    {
        let op_status = CallStatus::from_operation(
            operation.state,
            operation.outcome,
            operation.outcome_conflict,
            operation.effect_status,
        );
        if op_status.is_resolved() {
            return op_status;
        }
    }
    // A restart or reconciliation pass may leave `subject_intents.state` at
    // `unknown` even after durable E1 evidence resolved `operations` with
    // definite effect (`Complete` or `None`). Honor the durable E1 proof so
    // already-settled operations never accumulate as stale `Unknown` entries,
    // while keeping `Partial`/`Unknown`/conflicting outcomes strictly Unknown.
    if facts.dispatch_state == "unknown"
        && let Some(operation) = &facts.operation
        && operation.task_id == id
    {
        let op_status = CallStatus::from_operation(
            operation.state,
            operation.outcome,
            operation.outcome_conflict,
            operation.effect_status,
        );
        let definite_effect = matches!(
            operation.effect_status,
            shenko_types::operation::EffectStatus::Complete
                | shenko_types::operation::EffectStatus::None
        );
        if op_status.is_resolved() && definite_effect {
            if facts.kind == "publication" {
                return op_status;
            }
            if facts.kind == "delegation"
                && facts.task_state.as_deref() == Some("terminal")
                && facts.task_result.as_ref().is_some_and(|result| {
                    result.task_id == id
                        && result.operation_id == operation.operation_id
                        && Some(result.task_revision.0) == facts.task_revision
                })
            {
                return op_status;
            }
        }
    }
    if matches!(facts.dispatch_state.as_str(), "unknown" | "blocked") {
        return CallStatus::Unknown;
    }
    let Some(operation) = &facts.operation else {
        // `abort_request` is committed and nothing this task armed is still
        // open, so the task is deterministically cancelled.
        if facts.task_aborted && !facts.has_open_operation {
            return CallStatus::Cancelled;
        }
        // The handler refused before arming anything and is not retried: the
        // call failed without an effect. Its reason is a `runtime_error` fact.
        if facts.task_park.as_deref() == Some("handler_failed") && !facts.has_any_operation {
            return CallStatus::Executed { ok: false };
        }
        return if facts.task_state.is_some() { CallStatus::Pending } else { CallStatus::Unknown };
    };
    if operation.task_id != id {
        return CallStatus::Unknown;
    }
    let status = CallStatus::from_operation(operation.state, operation.outcome,
        operation.outcome_conflict, operation.effect_status);
    if !status.is_resolved() {
        return status;
    }
    // A finished operation is not yet a finished native task: T2 also waits
    // for owned children. A queue handoff alone is never a successful call.
    let terminal = facts.task_state.as_deref() == Some("terminal");
    let completed = match facts.kind.as_str() {
        "delegation" => terminal && facts.task_result.as_ref().is_some_and(|result|
            result.task_id == id && result.operation_id == operation.operation_id
                && Some(result.task_revision.0) == facts.task_revision),
        "publication" => terminal && facts.dispatch_state == "settled",
        _ => false,
    };
    if completed { status } else { CallStatus::Pending }
}

fn storage(error: impl std::fmt::Display) -> StorageError {
    StorageError(error.to_string())
}

impl HistorySource for StoreHistory {
    fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
        crate::preparation::check_preparation()?;
        let to = i64::try_from(to).unwrap_or(i64::MAX);
        let from = i64::try_from(from).map_err(storage)?;
        let events = self.store.branch_history_range(self.session_id, from, to).map_err(storage)?;
        let Some(last) = events.last() else { return Ok(Vec::new()) };
        let known = if self.native_reasoning {
            self.store.known_reasoning(&session_ranges(events.iter().map(|event| (event.session_id, event.seq)))).map_err(storage)?
        } else { KnownReasoning::default() };
        // The index follows the execution facts, so a long range does not look
        // up every past call again.
        let outcomes: HashMap<u64, Outcome> = {
            let mut index = self.cache.inner.lock();
            let last = u64::try_from(last.seq).map_err(storage)?;
            self.advance(&mut index, last)?;
            index.calls.range(u64::try_from(from).map_err(storage)?.min(last)..=last)
                .filter_map(|(seq, call)| Some((*seq, call.outcome()?))).collect()
        };
        events.into_iter().map(|event| {
            let outcome = u64::try_from(event.seq).ok().and_then(|seq| outcomes.get(&seq)).cloned();
            self.item_with(event, outcome, &known)
        }).collect()
    }

    fn read_event(&self, event_id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
        crate::preparation::check_preparation()?;
        self.store
            .branch_history_event(self.session_id, event_id)
            .map_err(storage)?
            .map(|event| self.item(event))
            .transpose()
    }

    fn call_items(&self, through: u64) -> Result<Vec<HistoryItem>, StorageError> {
        let mut index = self.cache.inner.lock();
        self.advance(&mut index, through)?;
        Ok(index.calls.range(..=through).map(|(_, call)| call.item.clone()).collect())
    }

    fn call_restore_spans(&self, through: u64, baseline: CallBaseline<'_>)
        -> Result<Vec<(u64, u64)>, StorageError> {
        let mut index = self.cache.inner.lock();
        self.advance(&mut index, through)?;
        if index.leaf != Some(through) {
            // Another reader advanced the shared index past this boundary, so
            // its unit components may include later results. Stay exact.
            let items: Vec<_> = index.calls.range(..=through).map(|(_, call)| call.item.clone()).collect();
            drop(index);
            return Ok(restore_spans(&items, baseline.states()));
        }
        Ok(index.restore_spans(through, baseline))
    }

    fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
        self.store
            .branch_history_leaf_seq(self.session_id)
            .map_err(storage)?
            .map(|seq| u64::try_from(seq).map_err(storage))
            .transpose()
    }
}

/// WindowLog over the store's `context_windows` chain for one scope. The
/// body is the committed window as JSON without derivative bytes; frames are
/// stored beside it in the same transaction and verified on read.
pub struct StoreWindowLog {
    store: Arc<Store>,
    scope_id: EntityId,
}

/// Stored derivative identity without the payload. `bytes` is the durable
/// byte length the store recorded; `blake3` is the digest the commit-time
/// writer verified, not a value recomputed by this reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DerivativeMeta {
    pub media_type: String,
    pub blake3: String,
    pub bytes: u64,
}

/// A committed window's durable facts without derivative payloads. Every
/// non-payload field of [`CommittedWindow`] is preserved verbatim:
/// `window.derivatives` is empty by construction and `derivatives` carries
/// the per-frame identity the store recorded.
#[derive(Debug, Clone)]
pub struct CommittedWindowMeta {
    /// Decoded committed body; `derivatives` is always empty here.
    pub window: CommittedWindow,
    pub derivatives: Vec<DerivativeMeta>,
}

/// One bounded page of committed window metadata, newest generation first.
#[derive(Debug, Clone)]
pub struct WindowMetaPage {
    /// Windows committed under the scope, regardless of this page's bounds.
    pub total: u64,
    /// More committed windows exist below this page's oldest generation.
    pub has_older: bool,
    pub windows: Vec<CommittedWindowMeta>,
}

impl WindowMetaPage {
    /// Decode the committed metadata with exactly the live window reader's
    /// format and entry validation. The input carries no derivative payloads.
    pub fn from_stored(page: StoredWindowPage) -> Result<Self, StorageError> {
        let mut windows = Vec::with_capacity(page.windows.len());
        for stored in page.windows {
            // The metadata page decodes the same committed bodies, so it
            // applies the same admission as the live reader.
            let window = decode_body(stored.window_id, &stored.body)?;
            windows.push(CommittedWindowMeta {
                window,
                derivatives: stored
                    .derivatives
                    .into_iter()
                    .map(|d| DerivativeMeta {
                        media_type: d.media_type,
                        blake3: d.blake3,
                        bytes: d.bytes,
                    })
                    .collect(),
            });
        }
        Ok(WindowMetaPage {
            total: u64::try_from(page.total).map_err(storage)?,
            has_older: page.has_older,
            windows,
        })
    }
}

/// Decode one committed body with the live reader's admission: a newer
/// format is refused instead of being guessed at, a mixed notebook never
/// reaches a reader, and a call-state delta must name a source to fold over.
fn decode_body(window_id: EntityId, body: &str) -> Result<CommittedWindow, StorageError> {
    let window: CommittedWindow = serde_json::from_str(body).map_err(storage)?;
    if window.id != window_id {
        return Err(storage(format!("window row {window_id} holds body of {}", window.id)));
    }
    if window.body_version > WINDOW_BODY_VERSION {
        return Err(storage(format!(
            "window row {window_id} holds body version {}, this reader understands up to {}",
            window.body_version, WINDOW_BODY_VERSION
        )));
    }
    crate::window::validate_entries(&window.entries)?;
    crate::window::validate_call_states(&window)?;
    Ok(window)
}

impl StoreWindowLog {
    pub fn new(store: Arc<Store>, scope_id: EntityId) -> Self {
        Self { store, scope_id }
    }

    fn encode(window: &CommittedWindow) -> Result<StoredContextWindow, StorageError> {
        Ok(StoredContextWindow {
            window_id: window.id,
            generation: i64::try_from(window.generation).map_err(storage)?,
            body: crate::window::encode_body(window)?,
            derivatives: window
                .derivatives
                .iter()
                .map(|d| StoredDerivative {
                    media_type: d.media_type.clone(),
                    blake3: d.blake3.clone(),
                    bytes: d.bytes.clone(),
                })
                .collect(),
        })
    }

    fn decode(stored: StoredContextWindow) -> Result<CommittedWindow, StorageError> {
        let mut window = decode_body(stored.window_id, &stored.body)?;
        window.derivatives = stored
            .derivatives
            .into_iter()
            .map(|d| Derivative { media_type: d.media_type, blake3: d.blake3, bytes: d.bytes })
            .collect();
        Ok(window)
    }

    /// The first window for this empty scope, from the newest cut that an
    /// ancestor branch made within the history this branch inherited.
    fn nearest_cut(&self) -> Result<Option<CommittedWindow>, StorageError> {
        let (mut branch, mut leaf) = (self.scope_id, u64::MAX);
        while let Some(fork) = self.store.subject_branch_fork(BranchId(branch.0)).map_err(storage)? {
            let Some(inherited) = fork.parent_history_leaf else { return Ok(None) };
            leaf = leaf.min(u64::try_from(inherited).map_err(storage)?);
            branch = EntityId(fork.parent_head.branch_id.0);
            let log = Self::new(Arc::clone(&self.store), branch);
            let mut before = i64::MAX.unsigned_abs();
            while let Some((window, _)) = log.older(before)? {
                before = window.generation;
                if window.covers_through.is_none_or(|covered| covered > leaf) { continue; }
                if window.holds_images() { return Ok(None); }
                let ledger = WindowLedger::new(Arc::new(log));
                let states = ledger.baseline(&window)?.states().clone();
                let mut window = window.forked(states);
                self.show_current_note(&mut window)?;
                return Ok(Some(window));
            }
        }
        Ok(None)
    }

    /// A carried cut shows the notebook as it was then. The journal of this
    /// branch has what the notebook is now.
    fn show_current_note(&self, window: &mut CommittedWindow) -> Result<(), StorageError> {
        let Some(at) = window.entries.iter().position(|entry| matches!(entry, WindowEntry::Note { .. })) else { return Ok(()) };
        match StoreNotesJournal::new(Arc::clone(&self.store), self.scope_id).visible().map_err(storage)?
            .filter(|note| !note.text.trim().is_empty())
        {
            Some(note) => window.entries[at] = WindowEntry::Note {
                revision: note.revision, source: note.source, tokens: crate::estimate_tokens(&note.text), text: note.text },
            None => { window.entries.remove(at); }
        }
        window.cost.window_tokens = window.entries.iter().map(WindowEntry::tokens).sum();
        window.cost.recompute_tokens = window.cost.window_tokens;
        Ok(())
    }

    /// Bounded page of committed window metadata, newest generation first:
    /// `before` excludes windows with `generation >= before`; at most `limit`
    /// windows are returned. Unlike [`WindowLog::all`], this never reads
    /// derivative payloads — the page carries their recorded identity and
    /// byte length, while bodies still decode through the same committed
    /// format. Read-only metadata cannot mint windows, so an empty chain
    /// yields an empty page rather than the lazily persisted genesis.
    pub fn meta_page(&self, before: Option<u64>, limit: u64) -> Result<WindowMetaPage, StorageError> {
        let before = before.map(|g| i64::try_from(g).map_err(storage)).transpose()?;
        let limit = i64::try_from(limit).map_err(storage)?;
        let page = self
            .store
            .context_window_meta_page(self.scope_id, before, limit)
            .map_err(storage)?;
        WindowMetaPage::from_stored(page)
    }
}

impl WindowLog for StoreWindowLog {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn head_id(&self) -> Result<Option<EntityId>, StorageError> {
        self.store.context_window_head_id(self.scope_id).map_err(storage)
    }

    fn head(&self) -> Result<CommittedWindow, StorageError> {
        if let Some(head) = self.store.context_window_head(self.scope_id).map_err(storage)? {
            return Self::decode(head);
        }
        // Lazily persist genesis. Losing the race to another writer is fine:
        // whoever landed first is the genesis everyone then reads.
        // A fork continues the history of its parent, so it starts from what
        // the parent already cut instead of from the whole raw history.
        let genesis = self.nearest_cut()?.unwrap_or_else(CommittedWindow::genesis);
        match self
            .store
            .append_context_window(self.scope_id, None, None, &Self::encode(&genesis)?)
            .map_err(storage)?
        {
            ContextWindowAppend::Appended | ContextWindowAppend::HeadChanged => {}
            ContextWindowAppend::ModelGenerationChanged { .. } => {
                return Err(storage("genesis append unexpectedly checked model generation"));
            }
        }
        self.store
            .context_window_head(self.scope_id)
            .map_err(storage)?
            .map(Self::decode)
            .transpose()?
            .ok_or_else(|| storage("genesis window missing after append"))
    }

    /// One body row: no archive count and no derivatives, which a
    /// call-state fold never needs.
    fn older(&self, before: u64) -> Result<Option<(CommittedWindow, usize)>, StorageError> {
        self.store.context_window_body_before(self.scope_id, i64::try_from(before).map_err(storage)?)
            .map_err(storage)?
            .map(|(window_id, body)| Ok((decode_body(window_id, &body)?, body.len())))
            .transpose()
    }

    fn all(&self) -> Result<Vec<CommittedWindow>, StorageError> {
        self.store
            .context_windows(self.scope_id)
            .map_err(storage)?
            .into_iter()
            .map(Self::decode)
            .collect()
    }

    fn append(
        &self,
        expected: EntityId,
        expected_model_generation: u64,
        window: &CommittedWindow,
    ) -> Result<WindowAppend, StorageError> {
        let expected_model_generation = i64::try_from(expected_model_generation).map_err(storage)?;
        match self
            .store
            .append_context_window(
                self.scope_id,
                Some(expected),
                Some(expected_model_generation),
                &Self::encode(window)?,
            )
            .map_err(storage)?
        {
            ContextWindowAppend::Appended => Ok(WindowAppend::Appended),
            ContextWindowAppend::HeadChanged => Ok(WindowAppend::SourceChanged),
            ContextWindowAppend::ModelGenerationChanged { current } => {
                Ok(WindowAppend::ModelGenerationChanged {
                    current: u64::try_from(current).map_err(storage)?,
                })
            }
        }
    }

    fn model_generation(&self) -> Result<u64, StorageError> {
        let generation = self.store.context_model_generation(self.scope_id).map_err(storage)?;
        u64::try_from(generation).map_err(storage)
    }

    fn model_profile(&self) -> Result<Option<(u64, String)>, StorageError> {
        self.store.context_profile(self.scope_id).map_err(storage)?
            .map(|(generation, profile)| Ok((u64::try_from(generation).map_err(storage)?, profile)))
            .transpose()
    }

    fn rebind_model(&self, generation: u64, profile_digest: &str) -> Result<(), StorageError> {
        let generation = i64::try_from(generation).map_err(storage)?;
        let generation_u64 = u64::try_from(generation).map_err(storage)?;
        let current = self.head()?;
        if self.model_profile()?.is_some_and(|(current, profile)|
            current == generation_u64 && profile.as_str() == profile_digest) {
            return Ok(());
        }
        let mut next = current.rebound(generation_u64);
        self.show_current_note(&mut next)?;
        WindowLedger::new(Arc::new(Self::new(Arc::clone(&self.store), self.scope_id))).bound_rebind(&current, &mut next)?;
        match self.store.rebind_context_model_generation(self.scope_id, current.id,
            i64::try_from(current.model_generation).map_err(storage)?, generation, profile_digest,
            &Self::encode(&next)?).map_err(storage)? {
            ContextWindowAppend::Appended => Ok(()),
            ContextWindowAppend::HeadChanged => Err(storage("context head changed during model rebind")),
            ContextWindowAppend::ModelGenerationChanged { current } => Err(storage(format!("context model generation changed to {current} during rebind"))),
        }
    }

    /// The highest installation epoch any committed window of this scope was
    /// prepared under. The bodies are read through the bounded metadata page,
    /// so no derivative payload is materialized to answer this.
    fn max_policy_epoch(&self) -> Result<u64, StorageError> {
        let mut highest = 0u64;
        let mut before = None;
        loop {
            let page = self.meta_page(before, 64)?;
            for meta in &page.windows {
                if let Some(base) = meta.window.base.as_ref() {
                    highest = highest.max(base.policy_epoch);
                }
            }
            if !page.has_older {
                break;
            }
            before = page.windows.last().map(|meta| meta.window.generation);
            if before.is_none() {
                break;
            }
        }
        Ok(highest)
    }
}

/// Branch journal of working notes over the store's `context_notes` table.
///
/// The durable journal is the authority: a restart resumes the same scope's
/// latest revision, and a clear stays a revision in the log. The size bound
/// and the compare-and-append rule belong to [`NotesJournal`], so a refused
/// write never reaches the store.
pub struct StoreNotesJournal {
    store: Arc<Store>,
    scope_id: EntityId,
}

impl StoreNotesJournal {
    pub fn new(store: Arc<Store>, scope_id: EntityId) -> Self {
        Self { store, scope_id }
    }

    fn note(stored: shenko_store::StoredContextNote) -> Result<NoteRevision, NotesError> {
        let source = NoteSource::from_label(&stored.source).ok_or_else(|| {
            NotesError::Storage(StorageError(format!(
                "note revision {} of scope {} carries source label {:?} this reader does not interpret",
                stored.revision, stored.scope_id, stored.source
            )))
        })?;
        let revision = u64::try_from(stored.revision).map_err(|_| {
            NotesError::Storage(StorageError(format!(
                "note revision {} of scope {} is negative",
                stored.revision, stored.scope_id
            )))
        })?;
        Ok(NoteRevision {
            scope_id: stored.scope_id,
            revision,
            text: stored.body,
            source,
            written_at_ms: stored.written_at_ms,
            visible: stored.visible,
        })
    }

    fn append(
        &self,
        expected_revision: u64,
        text: String,
        source: NoteSource,
        visible: bool,
    ) -> Result<NoteRevision, NotesError> {
        if text.len() > MAX_NOTE_BYTES {
            return Err(NotesError::Oversize { bytes: text.len(), limit: MAX_NOTE_BYTES });
        }
        let expected = (expected_revision > 0).then_some(i64::try_from(expected_revision).ok())
            .flatten();
        if expected_revision > 0 && expected.is_none() {
            return Err(NotesError::StaleRevision {
                expected: expected_revision,
                current: None,
            });
        }
        let written_at_ms = crate::notes::now_ms();
        match self
            .store
            .append_context_note(self.scope_id, expected, &text, source.label(), written_at_ms, visible)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))?
        {
            shenko_store::ContextNoteAppend::Appended { revision } => Ok(NoteRevision {
                scope_id: self.scope_id,
                revision: u64::try_from(revision).map_err(|_| {
                    NotesError::Storage(StorageError(format!(
                        "appended note revision {revision} is negative"
                    )))
                })?,
                text,
                source,
                written_at_ms,
                visible,
            }),
            shenko_store::ContextNoteAppend::Stale { current } => {
                Err(NotesError::StaleRevision {
                    expected: expected_revision,
                    current: current.and_then(|revision| u64::try_from(revision).ok()),
                })
            }
        }
    }
}

impl NotesJournal for StoreNotesJournal {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn head(&self) -> Result<Option<NoteRevision>, NotesError> {
        self.store
            .context_note_head(self.scope_id)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))?
            .map(Self::note)
            .transpose()
    }

    fn revisions(&self, limit: u64) -> Result<Vec<NoteRevision>, NotesError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.store
            .context_note_page(self.scope_id, None, limit)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))?
            .into_iter()
            .map(Self::note)
            .collect()
    }

    /// Seal one retained revision's bytes into the content store and return
    /// the reference (content is immutable and addressed by
    /// digest).
    ///
    /// The journal row is never rewritten: sealing is idempotent (the same
    /// bytes address the same object), the retained `body` stays the row's
    /// own immutable payload, and a reader that only needs digest-addressed
    /// access gets the reference without a memo column or a backfill UPDATE.
    fn content(&self, revision: u64) -> Result<Option<ObjectRef>, NotesError> {
        let Some(note) = self.revision(revision)? else {
            return Ok(None);
        };
        let sealed = self
            .store
            .cas
            .seal_object(
                note.text.as_bytes(),
                crate::notes::NOTE_MEDIA_TYPE,
                "context-notes",
                "text",
                1,
            )
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))?;
        Ok(Some(sealed.object))
    }

    fn replace(
        &self,
        expected_revision: u64,
        text: &str,
        source: NoteSource,
    ) -> Result<NoteRevision, NotesError> {
        if text.trim().is_empty() {
            return Err(NotesError::Empty);
        }
        self.append(expected_revision, text.to_owned(), source, true)
    }

    fn clear(&self, expected_revision: u64) -> Result<NoteRevision, NotesError> {
        self.append(expected_revision, String::new(), NoteSource::Reset, false)
    }

    fn adopt_from(&self, source: &dyn NotesJournal) -> Result<Option<NoteRevision>, NotesError> {
        if let Some(note) = self.head()? {
            return Err(NotesError::AlreadyJournaled { revision: note.revision });
        }
        let Some(note) = source.visible()? else {
            return Ok(None);
        };
        if note.text.trim().is_empty() {
            return Ok(None);
        }
        self.append(0, note.text, NoteSource::Fork, true).map(Some)
    }
}

/// Durable arm/answer of explicit rollover requests over the store's
/// `context_rollover_requests` row.
///
/// The row is the authority across a restart: a request armed before the
/// process stopped is still pending afterwards, and the committed window that
/// answered it is recorded, so a restart cannot cut the same boundary again and
/// a repeated adoption cannot rewrite the audit. A request is not a window and
/// never cuts history.
pub struct StoreRolloverJournal {
    store: Arc<Store>,
    scope_id: EntityId,
}

impl StoreRolloverJournal {
    pub fn new(store: Arc<Store>, scope_id: EntityId) -> Self {
        Self { store, scope_id }
    }

    fn from_stored(stored: shenko_store::StoredRolloverRequest) -> RolloverRequest {
        RolloverRequest {
            request_id: stored.request_id,
            scope_id: stored.scope_id,
            requested_at_ms: stored.requested_at_ms,
        }
    }
}

impl RolloverJournal for StoreRolloverJournal {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn request(&self, requested_at_ms: i64) -> Result<RolloverRequest, NotesError> {
        self.store
            .arm_context_rollover(self.scope_id, requested_at_ms)
            .map(Self::from_stored)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))
    }

    fn pending(&self) -> Result<Option<RolloverRequest>, NotesError> {
        Ok(self
            .store
            .context_rollover_request(self.scope_id)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))?
            .filter(|stored| stored.consumed_window.is_none())
            .map(Self::from_stored))
    }

    fn consume(&self, window: EntityId) -> Result<bool, NotesError> {
        self.store
            .consume_context_rollover(self.scope_id, window)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))
    }
}

/// Durable once-per-window reminder answer over the store's
/// `context_rollover_reminders` rows.
///
/// The row is the authority across a restart: a window that already received
/// its one reminder keeps it answered, so a new process inside the same window
/// is silent instead of repeating prompt material the model already saw. The
/// row is not a window and never cuts history, and it is a different fact from
/// an explicit rollover request — nothing here answers that request.
pub struct StoreReminderJournal {
    store: Arc<Store>,
    scope_id: EntityId,
}

impl StoreReminderJournal {
    pub fn new(store: Arc<Store>, scope_id: EntityId) -> Self {
        Self { store, scope_id }
    }
}

impl ReminderJournal for StoreReminderJournal {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn issued(&self, window: EntityId) -> Result<bool, NotesError> {
        self.store
            .context_reminder_issued(self.scope_id, window)
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))
    }

    fn mark_issued(&self, window: EntityId, policy_epoch: u64) -> Result<bool, NotesError> {
        let epoch = i64::try_from(policy_epoch).map_err(|_| {
            NotesError::Storage(StorageError(format!(
                "policy epoch {policy_epoch} does not fit the durable reminder record"
            )))
        })?;
        self.store
            .record_context_reminder(self.scope_id, window, epoch, crate::notes::now_ms())
            .map_err(|error| NotesError::Storage(StorageError(error.to_string())))
    }
}

#[cfg(test)]
mod notes_journal_tests {
    use super::*;

    fn open(dir: &std::path::Path) -> Arc<Store> {
        Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap())
    }

    #[test]
    fn durable_note_journal_is_bounded_compare_and_append_and_reopens() {
        let dir = std::env::temp_dir().join(format!("shenko-notes-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let scope = EntityId::new();
        let store = open(&dir);
        let journal = StoreNotesJournal::new(Arc::clone(&store), scope);

        let first = journal.replace(0, "first working state", NoteSource::Tool).unwrap();
        assert_eq!(first.revision, 1);
        assert_eq!(
            journal.replace(0, "stale writer", NoteSource::Tool),
            Err(NotesError::StaleRevision { expected: 0, current: Some(1) })
        );
        // The bound is UTF-8 bytes and is checked before anything is appended.
        let oversized = "x".repeat(MAX_NOTE_BYTES + 1);
        assert_eq!(
            journal.replace(1, &oversized, NoteSource::Tool),
            Err(NotesError::Oversize { bytes: MAX_NOTE_BYTES + 1, limit: MAX_NOTE_BYTES })
        );
        assert_eq!(journal.head().unwrap().unwrap().text, "first working state");
        // Exactly the limit in multi-byte text is admitted; one byte more is not.
        let exact = "汉".repeat(MAX_NOTE_BYTES / 3);
        assert!(exact.len() <= MAX_NOTE_BYTES);
        let second = journal.replace(1, &exact, NoteSource::Tool).unwrap();
        assert_eq!(second.revision, 2);
        assert_eq!(journal.replace(2, &format!("{exact}汉"), NoteSource::Tool), Err(NotesError::Oversize {
            bytes: exact.len() + 3,
            limit: MAX_NOTE_BYTES,
        }));

        // A clear is a revision: the journal keeps it and hides the notebook.
        let cleared = journal.clear(2).unwrap();
        assert_eq!(cleared.revision, 3);
        assert!(!cleared.visible);
        assert!(journal.visible().unwrap().is_none());
        // Rewriting after a clear continues the journal; the cleared note never
        // resurfaces as the visible notebook.
        let rewritten = journal.replace(3, "state after reset", NoteSource::Tool).unwrap();
        assert_eq!(rewritten.revision, 4);
        assert_eq!(journal.visible().unwrap().unwrap().text, "state after reset");
        assert_eq!(journal.revisions(10).unwrap().len(), 4);

        // Reopen: the same scope resumes at the same head without a plugin.
        drop(journal);
        drop(store);
        let reopened = StoreNotesJournal::new(open(&dir), scope);
        let head = reopened.head().unwrap().unwrap();
        assert_eq!(head.revision, 4);
        assert_eq!(head.text, "state after reset");
        assert_eq!(head.source, NoteSource::Tool);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn fork_adoption_copies_the_source_notebook_once() {
        let dir = std::env::temp_dir().join(format!("shenko-notes-fork-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = open(&dir);
        let source_scope = EntityId::new();
        let source = StoreNotesJournal::new(Arc::clone(&store), source_scope);
        source.replace(0, "branch state worth carrying", NoteSource::Tool).unwrap();
        let fork = StoreNotesJournal::new(Arc::clone(&store), EntityId::new());
        let adopted = fork.adopt_from(&source).unwrap().unwrap();
        assert_eq!(adopted.source, NoteSource::Fork);
        assert_eq!(adopted.text, "branch state worth carrying");
        assert_eq!(fork.visible().unwrap().unwrap().text, "branch state worth carrying");
        assert_eq!(
            fork.adopt_from(&source),
            Err(NotesError::AlreadyJournaled { revision: 1 })
        );
        // A fork of a cleared notebook carries nothing, not the older revision.
        source.clear(1).unwrap();
        let second = StoreNotesJournal::new(Arc::clone(&store), EntityId::new());
        assert_eq!(second.adopt_from(&source).unwrap(), None);
        assert!(second.head().unwrap().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn durable_rollover_request_is_armed_once_answered_once_and_survives_reopen() {
        let dir = std::env::temp_dir().join(format!("shenko-rollover-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let scope = EntityId::new();
        let store = open(&dir);
        let journal = StoreRolloverJournal::new(Arc::clone(&store), scope);
        assert!(journal.pending().unwrap().is_none());

        let armed = journal.request(1_760_000_000_000).unwrap();
        // A repeated request before the boundary keeps the first one.
        let again = journal.request(1_760_000_000_999).unwrap();
        assert_eq!(again.request_id, armed.request_id);
        assert_eq!(again.requested_at_ms, armed.requested_at_ms);
        assert_eq!(journal.pending().unwrap().unwrap().request_id, armed.request_id);

        drop(journal);
        drop(store);
        let store = open(&dir);
        let journal = StoreRolloverJournal::new(Arc::clone(&store), scope);
        assert_eq!(
            journal.pending().unwrap().unwrap().request_id,
            armed.request_id,
            "an armed request survives a restart"
        );

        let window = EntityId::new();
        assert!(journal.consume(window).unwrap());
        assert!(!journal.consume(EntityId::new()).unwrap(), "an answered request is not rewritten");
        assert!(journal.pending().unwrap().is_none());
        drop(journal);
        drop(store);
        let store = open(&dir);
        let journal = StoreRolloverJournal::new(store, scope);
        assert!(journal.pending().unwrap().is_none(), "the answer survives a restart");
        // A later request is a new fact, not a replay of the answered one.
        let later = journal.request(1_760_000_001_000).unwrap();
        assert_ne!(later.request_id, armed.request_id);
        assert_eq!(journal.pending().unwrap().unwrap().request_id, later.request_id);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn durable_reminder_answer_is_recorded_once_and_survives_reopen() {
        let dir = std::env::temp_dir().join(format!("shenko-reminder-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let scope = EntityId::new();
        let window = EntityId::new();
        let store = open(&dir);
        let journal = StoreReminderJournal::new(Arc::clone(&store), scope);
        assert!(!journal.issued(window).unwrap(), "no row means this window was not reminded");
        assert!(journal.mark_issued(window, 7).unwrap());
        // A repeated acknowledgement is idempotent: the first record stands.
        assert!(!journal.mark_issued(window, 9).unwrap());
        assert!(journal.issued(window).unwrap());
        // An epoch that cannot be stored is refused instead of truncated.
        assert!(journal.mark_issued(EntityId::new(), u64::MAX).is_err());

        drop(journal);
        drop(store);
        let store = open(&dir);
        let journal = StoreReminderJournal::new(Arc::clone(&store), scope);
        assert!(journal.issued(window).unwrap(), "a restart inside the same window stays silent");
        assert!(!journal.issued(EntityId::new()).unwrap(), "a new window is a new opportunity");
        // The same window id under another branch is another branch's fact.
        let other = StoreReminderJournal::new(Arc::clone(&store), EntityId::new());
        assert!(!other.issued(window).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn journal_of_another_scope_is_refused_by_scope_identity() {
        let dir = std::env::temp_dir().join(format!("shenko-notes-scope-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = open(&dir);
        let scope = EntityId::new();
        let mine = StoreNotesJournal::new(Arc::clone(&store), scope);
        let other = StoreNotesJournal::new(Arc::clone(&store), EntityId::new());
        mine.replace(0, "mine", NoteSource::Tool).unwrap();
        other.replace(0, "theirs", NoteSource::Tool).unwrap();
        assert_eq!(mine.scope_id(), scope);
        assert_eq!(mine.visible().unwrap().unwrap().text, "mine");
        assert_eq!(other.visible().unwrap().unwrap().text, "theirs");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod meta_page_tests {
    use super::*;
    use crate::WindowEntry;

    /// The ledger decodes a durable head once per identity: repeated reads
    /// share it, and a head another writer appended is read afresh.
    #[test]
    fn ledger_reuses_a_decoded_head_until_the_log_head_changes() {
        let dir = std::env::temp_dir().join(format!("shenko-head-cache-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let scope = EntityId::new();
        let ledger = crate::WindowLedger::new(Arc::new(StoreWindowLog::new(Arc::clone(&store), scope)));
        let genesis = ledger.current().unwrap();
        assert!(Arc::ptr_eq(&genesis, &ledger.current().unwrap()));

        let other = StoreWindowLog::new(store, scope);
        let mut next = CommittedWindow::genesis();
        next.generation = genesis.generation + 1;
        next.base = Some(crate::WindowBase {
            source_window: genesis.id, leaf_seq: 0,
            model_generation: genesis.model_generation, policy_epoch: 0,
        });
        assert_eq!(other.append(genesis.id, 0, &next).unwrap(), WindowAppend::Appended);
        let head = ledger.current().unwrap();
        assert_eq!(head.id, next.id);
        assert!(Arc::ptr_eq(&head, &ledger.current().unwrap()));
    }

    /// A persisted version 4 body is a complete baseline as stored; a
    /// version 5 delta over it folds to the baseline its commit observed
    /// without reading anything older (here an undecodable body), and a
    /// delta whose source is not its predecessor fails closed.
    #[test]
    fn v4_bodies_fold_as_complete_and_deltas_fail_closed() {
        use crate::{CostReport, MemoryHistory, PolicyManifest, PreparedWindow, WindowLedger};
        let dir = std::env::temp_dir().join(format!("shenko-delta-fold-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let scope = EntityId::new();
        let log = Arc::new(StoreWindowLog::new(Arc::clone(&store), scope));
        let genesis = log.head().unwrap();
        let history = MemoryHistory::new();
        let settled = CallStatus::Executed { ok: true };
        for index in 0..100 {
            history.append(ItemKind::ToolCall { call_id: format!("call-{index}"), tool: "native".into(),
                args_ref: "args".into(), status: settled }, "call", 1);
            history.append(ItemKind::ToolResult { call_id: format!("call-{index}"), status: settled }, "result", 1);
        }
        let observed = |leaf: u64| {
            let mut states = crate::history::CallStates::new();
            for item in history.call_items(leaf).unwrap() {
                if let ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status } = item.kind {
                    states.entry(call_id).or_default().push((item.at.seq, status));
                }
            }
            states
        };
        // A body older than the checkpoint that no reader can decode.
        let unreadable = EntityId::new();
        assert_eq!(store.append_context_window(scope, Some(genesis.id), Some(0), &StoredContextWindow {
            window_id: unreadable, generation: 1, body: "{\"truncated\"".into(), derivatives: Vec::new() }).unwrap(),
            ContextWindowAppend::Appended);
        // The shape a version 4 writer persisted: no delta marker at all.
        let v4 = EntityId::new();
        let body = serde_json::json!({
            "id": v4, "generation": 2, "body_version": 4,
            "base": {"source_window": unreadable, "leaf_seq": 199, "model_generation": 0, "policy_epoch": 0},
            "policy_id": "fixture", "policy_version": "1",
            "entries": [{"Pointer": {"from": 0, "to": 199, "note": "archived", "tokens": 1}}],
            "call_states": observed(199), "derivatives": [], "covers_through": 199,
            "model_generation": 0, "cost": CostReport::default(),
        }).to_string();
        assert!(!body.contains("call_states_delta"));
        assert_eq!(store.append_context_window(scope, Some(unreadable), Some(0), &StoredContextWindow {
            window_id: v4, generation: 2, body, derivatives: Vec::new() }).unwrap(), ContextWindowAppend::Appended);
        let stored = log.head().unwrap();
        assert!(stored.body_version == 4 && !stored.call_states_delta);
        assert_eq!(stored.call_states, observed(199));

        history.set_call_status("call-5", CallStatus::Unknown);
        history.append(ItemKind::ToolCall { call_id: "late".into(), tool: "native".into(),
            args_ref: "args".into(), status: CallStatus::Pending }, "call", 1);
        let ledger = WindowLedger::new(log.clone());
        let delta = ledger.commit(PreparedWindow {
            base: crate::WindowBase { source_window: v4, leaf_seq: 200, model_generation: 0, policy_epoch: 0 },
            policy: PolicyManifest { id: "fixture".into(), version: "1".into(), ..PolicyManifest::default() },
            entries: vec![WindowEntry::Pointer { from: 0, to: 200, note: "archived".into(), tokens: 1 }],
            carried_calls: vec![], derivatives: vec![], cost: CostReport::default(),
        }, &history).unwrap();
        assert!(delta.call_states_delta && delta.body_version == WINDOW_BODY_VERSION);
        assert_eq!(delta.call_states.keys().map(String::as_str).collect::<Vec<_>>(), vec!["call-5", "late"]);
        // A reopened ledger folds the stored delta over the untouched v4 body
        // and stops there, never decoding the body below it.
        let cold = WindowLedger::new(Arc::new(StoreWindowLog::new(Arc::clone(&store), scope)));
        let head = cold.current().unwrap();
        assert_eq!(*head, delta);
        let complete = CommittedWindow { call_states: observed(200), call_states_delta: false, ..delta.clone() };
        assert_eq!(cold.project(&head, &history).unwrap(), WindowLedger::default().project(&complete, &history).unwrap());

        // A delta whose recorded source is not the window before it.
        let mut orphan = CommittedWindow::genesis();
        orphan.generation = delta.generation + 1;
        orphan.base = Some(crate::WindowBase { source_window: EntityId::new(), leaf_seq: 200, model_generation: 0, policy_epoch: 0 });
        orphan.entries = vec![WindowEntry::Pointer { from: 0, to: 200, note: "archived".into(), tokens: 1 }];
        orphan.call_states_delta = true;
        assert_eq!(log.append(delta.id, 0, &orphan).unwrap(), WindowAppend::Appended);
        let error = WindowLedger::new(log.clone()).project(&log.head().unwrap(), &history).unwrap_err();
        assert!(error.0.contains("folds its call states over"), "{error}");
        // A delta that names no source at all is refused when decoded.
        let mut sourceless = CommittedWindow::genesis();
        sourceless.generation = orphan.generation + 1;
        sourceless.call_states_delta = true;
        assert_eq!(log.append(orphan.id, 0, &sourceless).unwrap(), WindowAppend::Appended);
        assert!(log.head().unwrap_err().0.contains("without a version 5 base"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn meta_page_bounds_cost_and_preserves_identity_without_payloads() {
        let dir = std::env::temp_dir().join(format!("shenko-meta-page-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let log = StoreWindowLog::new(store, EntityId::new());

        let genesis = log.head().unwrap();
        let mut window = CommittedWindow::genesis();
        window.id = EntityId::new();
        window.generation = genesis.generation + 1;
        window.base = Some(crate::WindowBase {
            source_window: genesis.id,
            leaf_seq: 7,
            model_generation: genesis.model_generation,
            policy_epoch: 0,
        });
        window.policy_id = Some("snapcompact".into());
        window.entries.push(WindowEntry::Image { from: 1, to: 9, derivative: 0, tokens: 7 });
        window.derivatives.push(Derivative::new("image/png", vec![1, 2, 3]));
        window.call_states.insert("call-1".into(), vec![(3, CallStatus::Unknown)]);
        window.cost.window_tokens = 7;
        assert_eq!(log.append(genesis.id, 0, &window).unwrap(), WindowAppend::Appended);

        // First page: only the newest window, with a truthful older cursor.
        let page = log.meta_page(None, 1).unwrap();
        assert_eq!(page.total, 2);
        assert!(page.has_older);
        let [meta] = page.windows.as_slice() else { panic!("one window per page") };
        assert_eq!(meta.window.id, window.id);
        assert_eq!(meta.window.policy_id.as_deref(), Some("snapcompact"));
        assert_eq!(meta.window.call_states, window.call_states);
        assert_eq!(meta.window.cost.window_tokens, 7);
        // The committed body never carries payloads: identity without bytes.
        assert!(meta.window.derivatives.is_empty());
        let [frame] = meta.derivatives.as_slice() else { panic!("one derivative") };
        assert_eq!(frame.blake3, window.derivatives[0].blake3);
        assert_eq!(frame.bytes, 3);

        // Cursor below the page's oldest generation reaches only genesis.
        let rest = log.meta_page(Some(meta.window.generation), 8).unwrap();
        assert_eq!(rest.total, 2);
        assert!(!rest.has_older);
        let [oldest] = rest.windows.as_slice() else { panic!("one older window") };
        assert_eq!(oldest.window.id, genesis.id);
        assert!(oldest.derivatives.is_empty());

        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod projection_index_tests {
    use super::*;
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::{LedgerSeq, RecordRevision};
    use shenko_types::object::{ArtifactRef, VersionRef};
    use shenko_types::operation::{AuthorityRef, EffectStatus, OperationContractRef,
        OperationOutcome, OperationRecord, OperationState};
    use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};

    #[test]
    fn execution_index_reads_only_new_raw_and_rebuilds_after_reopen() {
        let dir = std::env::temp_dir().join(format!("shenko-call-index-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("shenko.db");
        let cas = dir.join("cas");
        let store = Arc::new(Store::open(db.clone(), cas.clone()).unwrap());
        let (scope, agent, operation_id) = (EntityId::new(), EntityId::new(), EntityId::new());
        // Typed retained-operation fixture through the public ledger writer.
        // This verifies cache invalidation, not a provider effect/admission.
        let object = store.cas.seal_object(b"{}", "application/json", "fixtures", "fixture", 1).unwrap().object;
        use shenko_types::ids::{BranchId, ControllerEpoch, RuntimeGeneration};
        use shenko_types::subject::{GenesisRef, SubjectBranchHead, SubjectGenesis,
            SubjectMode, SubjectStep, SubjectStepState};
        use shenko_types::task::TaskRecord;
        let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
        let genesis = SubjectGenesis {
            genesis_id: EntityId::new(), subject_id: agent, bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(), seed_manifest_ref: object.clone(),
            initial_profile_ref: object.clone(), home_manifest_ref: object.clone(),
            bootstrap_event_ref: object.clone(), created_commit: commit,
        };
        let root = TaskRecord::subject_root(EntityId::new(), agent, object.clone(), commit);
        let mut head = SubjectBranchHead {
            branch_origin: None, agent_id: agent, branch_id: BranchId(scope.0),
            subject_root_task_id: root.task_id, controller_epoch: ControllerEpoch(0),
            software_generation: RuntimeGeneration("projection-index-fixture".into()),
            genesis_ref: GenesisRef { ledger_id: commit.ledger_id, genesis_id: genesis.genesis_id },
            committed_step_no: 0, committed_step_id: None, committed_at: commit,
            next_step_id: EntityId::new(), mode: SubjectMode::Active,
            mode_reason_ref: None, record_revision: RecordRevision(0),
        };
        let step = SubjectStep {
            step_id: head.next_step_id, branch_id: head.branch_id.clone(), step_no: 1,
            expected_parent_commit: commit, controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(), state: SubjectStepState::Planned,
            input_plan_ref: None, context_revision: None, active_request_id: None,
            active_attempt_id: None, model_result_ref: None, model_outcome_ref: None,
            decision_ref: None, commit_ref: None, retry_reason_ref: None,
            record_revision: RecordRevision(0), created_by_step_id: None,
        };
        head.committed_at = store.initialize_genesis(&genesis, &head, &step, &root).unwrap().commit_ref;
        let mut operation = OperationRecord {
            record_schema_version: 1, operation_id, record_revision: RecordRevision(0),
            task_id: EntityId::new(), logical_key: "index-fixture".into(), operation_name: "fixture".into(),
            input_schema_version: 1, output_schema_version: 1,
            final_input_ref: object.clone(), input_digest: object.digest.clone(),
            contract_ref: OperationContractRef { plugin_id: EntityId::new(),
                artifact_digest: object.digest.clone(), contract_digest: object.digest.clone(),
                receipt_reader_ref: VersionRef {
                    artifact: ArtifactRef { digest: object.digest.clone(), locator: object.locator.clone() },
                    symbol: "fixture".into(), schema: object.codec.clone(),
                } },
            resource_bindings_ref: object.clone(),
            authority_ref: AuthorityRef { delegation_id: EntityId::new(),
                delegation_revision: RecordRevision(0), decision_ref: EntityId::new() },
            acceptance_predicate_ref: object.clone(), retry_contract_ref: object,
            checkpoint_scope_ref: None, state: OperationState::InFlight, outcome: None,
            outcome_conflict: false, effect_status: EffectStatus::Unknown,
            retry_of: None, compensates: None, possible_duplicate_of: vec![],
            prepared_commit: CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO),
            evidence_through: None,
        };
        let mut batch = WriteBatch::new();
        batch.operation_upserts.push(operation.clone());
        batch.raw_session_upserts.push(RawSession { session_id: scope, agent_id: agent,
            started_at: "2026-11-17T00:00:00Z".into(), data: "{}".into() });
        batch.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id: scope,
            seq: 0, event_type: "tool_call".into(), role: "assistant".into(),
            data: serde_json::json!({"v":1,"text":"body must not accumulate in index","call_id":operation_id,
                "operation_id":operation_id,"tool":"fixture","args_ref":"original"}).to_string() });
        batch.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id: scope,
            seq: 1, event_type: "user".into(), role: "user".into(), data: "long raw history ".repeat(4096) });
        store.commit(batch).unwrap();
        let parent_scope = scope;
        let scope = EntityId::new();
        // The parent already cut this history, and then only changed its tools.
        let parent = Arc::new(StoreWindowLog::new(store.clone(), parent_scope));
        let parent_history = StoreHistory::new(store.clone(), parent_scope, Arc::new(crate::estimate_tokens));
        let parent_ledger = WindowLedger::new(parent.clone());
        let entry = crate::WindowEntry::Pointer { from: 0, to: 1, note: "archived".into(), tokens: 1 };
        let notes = StoreNotesJournal::new(store.clone(), parent_scope);
        notes.replace(0, "cleared before the fork", NoteSource::Tool).unwrap();
        let written = WindowEntry::Note { revision: 1, source: NoteSource::Tool,
            text: "cleared before the fork".into(), tokens: 5 };
        let cut = parent_ledger.commit(crate::PreparedWindow {
            base: crate::WindowBase { source_window: parent_ledger.current().unwrap().id, leaf_seq: 1,
                model_generation: 0, policy_epoch: 0 },
            policy: crate::PolicyManifest::default(), entries: vec![written, entry.clone()],
            carried_calls: vec![], derivatives: vec![], cost: crate::CostReport::default(),
        }, &parent_history).unwrap();
        notes.replace(1, "written after the cut", NoteSource::Tool).unwrap();
        for generation in 1..=6 { parent.rebind_model(generation, &format!("other tools {generation}")).unwrap(); }
        let kept = parent.head().unwrap();
        assert_eq!((&kept.entries[1..], kept.covers_through), (&cut.entries[1..], Some(1)));
        assert!(matches!(&kept.entries[0], WindowEntry::Note { revision: 2, text, .. } if text == "written after the cut"));
        assert!(parent.all().unwrap().iter().skip(2).any(|window| !window.call_states_delta),
            "rebinds keep the limit on what a cold fold reads");
        notes.clear(2).unwrap();
        let fork = store.fork_subject_branch(&head, BranchId(scope.0), "projection cache ancestry").unwrap();
        assert_eq!(fork.parent_history_leaf, Some(1));
        let first = StoreWindowLog::new(store.clone(), scope).head().unwrap();
        assert_eq!((first.entries, first.covers_through, first.generation), (vec![entry], Some(1), 0),
            "a fork starts from the cut of its parent with its own notebook, not from the whole raw history");
        assert_eq!(first.call_states, cut.call_states);
        assert!(!first.call_states_delta);
        let cache = Arc::new(HistoryProjectionCache::default());
        let history = StoreHistory::with_cache(store.clone(), scope, Arc::new(crate::estimate_tokens), cache.clone());
        let first = history.call_items(1).unwrap();
        assert!(matches!(first[0].kind, ItemKind::ToolCall { status: CallStatus::Pending, .. }));
        assert!(first[0].text.is_empty());
        assert_eq!(cache.inner.lock().call_rows_scanned, 1);
        assert_eq!(cache.inner.lock().leaf, Some(1));
        assert_eq!(cache.inner.lock().calls[&0].scope, parent_scope,
            "inherited metadata retains the original evidence scope");
        history.call_items(1).unwrap();
        assert_eq!(cache.inner.lock().call_rows_scanned, 1, "a second projection must not reread calls");
        let (window, empty) = (EntityId::new(), crate::history::CallStates::new());
        assert_eq!(history.call_restore_spans(1, CallBaseline::new(window, 1, &empty)).unwrap(), vec![(0, 0)],
            "an unresolved call is restored");
        let evaluated = cache.inner.lock().restore_ids_evaluated;
        history.call_restore_spans(1, CallBaseline::new(window, 1, &empty)).unwrap();
        assert_eq!(cache.inner.lock().restore_ids_evaluated, evaluated,
            "an unchanged boundary against the same window compares nothing again");
        operation.record_revision = RecordRevision(1);
        operation.state = OperationState::Resolved;
        operation.outcome = Some(OperationOutcome::Succeeded);
        operation.effect_status = EffectStatus::Complete;
        let mut terminal = WriteBatch::new();
        terminal.operation_upserts.push(operation);
        store.commit(terminal).unwrap();
        assert!(matches!(history.call_items(1).unwrap()[0].kind,
            ItemKind::ToolCall { status: CallStatus::Executed { ok: true }, .. }));
        assert_eq!(cache.inner.lock().call_rows_scanned, 1, "changed execution must use the binding index");
        assert_eq!(history.call_restore_spans(1, CallBaseline::new(window, 1, &empty)).unwrap(), vec![(0, 0)]);
        assert_eq!(cache.inner.lock().restore_ids_evaluated, evaluated + 1,
            "a refreshed binding compares only its own call again");
        let mut tail = WriteBatch::new();
        tail.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id: scope,
            seq: 2, event_type: "user".into(), role: "user".into(), data: "new tail".into() });
        tail.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id: parent_scope,
            seq: 2, event_type: "tool_result".into(), role: "tool".into(),
            data: serde_json::json!({"call_id":operation_id,"operation_id":operation_id,
                "text":"parent append outside frozen prefix"}).to_string() });
        store.commit(tail).unwrap();
        assert_eq!(history.call_items(2).unwrap().len(), 1,
            "post-fork parent calls are outside the child's ancestral bounds");
        assert_eq!(cache.inner.lock().call_rows_scanned, 1, "ordinary tail bodies never enter call pages");
        assert_eq!(cache.inner.lock().leaf, Some(2), "an empty call page still exhausts its raw bound");
        let mut result = WriteBatch::new();
        result.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id: scope,
            seq: 3, event_type: "tool_result".into(), role: "tool".into(),
            data: serde_json::json!({"v":1,"call_id":operation_id,"operation_id":operation_id,
                "text":"original result"}).to_string() });
        store.commit(result).unwrap();
        assert_eq!(history.call_items(2).unwrap().len(), 1, "fixed bound excludes the late result");
        let calls = history.call_items(3).unwrap();
        assert_eq!(calls.len(), 2);
        assert!(matches!(calls[1].kind, ItemKind::ToolResult { status: CallStatus::Executed { ok: true }, .. }));
        assert_eq!(cache.inner.lock().call_rows_scanned, 2);
        assert_eq!(history.read_range(1, 3).unwrap()[2].text, "original result");
        let (last, unknown) = (3 + TAIL_BATCH as u64, EntityId::new());
        let mut more = WriteBatch::new();
        for seq in 4..=last {
            let operation = if seq == last { unknown } else { operation_id };
            more.session_event_upserts.push(RawSessionEvent { event_id: EntityId::new(), session_id: scope,
                seq: i64::try_from(seq).unwrap(), event_type: "tool_call".into(), role: "assistant".into(),
                data: serde_json::json!({"v":1,"call_id":format!("later-{seq}"),"operation_id":operation}).to_string() });
        }
        store.commit(more).unwrap();
        // The preparer warms the shared index through a view that only reads.
        let warm = StoreHistory::with_cache(store.cancellable_history_view(|| false).unwrap(), scope,
            Arc::new(crate::estimate_tokens), cache.clone());
        warm.call_items(last).unwrap();
        drop((warm, history));
        drop(store);
        let reopened = Arc::new(Store::open(db, cas).unwrap());
        let history = StoreHistory::new(reopened, scope, Arc::new(crate::estimate_tokens));
        let reads = || history.cache.outcomes_read.load(std::sync::atomic::Ordering::Relaxed);
        let rebuilt = history.call_items(last).unwrap();
        assert_eq!(rebuilt.len(), 2 + TAIL_BATCH);
        assert_eq!(history.cache.inner.lock().call_rows_scanned, 2 + TAIL_BATCH);
        // The start after that finds the full page and reads only the rest.
        let again = StoreHistory::new(history.store.clone(), scope, Arc::new(crate::estimate_tokens));
        assert_eq!(serde_json::to_value(again.call_items(last).unwrap()).unwrap(), serde_json::to_value(&rebuilt).unwrap());
        assert_eq!(again.cache.inner.lock().call_rows_scanned, 2 + TAIL_BATCH - CALL_PAGE);
        assert_eq!(serde_json::to_value(again.call_items(2).unwrap()).unwrap(),
            serde_json::to_value(StoreHistory::new(history.store.clone(), scope, Arc::new(crate::estimate_tokens))
                .call_items(2).unwrap()).unwrap(), "a page beyond the asked end is not used");
        assert_eq!(reads(), 1, "only the unknown outcome is read again");
        assert_eq!(history.read_range(0, last).unwrap().len(), rebuilt.len() + 2);
        assert_eq!(reads(), 1, "a range takes the outcomes from the index");
        assert!(matches!(rebuilt.last().unwrap().kind, ItemKind::ToolCall { status: CallStatus::Unknown, .. }));
        assert!(matches!(rebuilt[0].kind,
            ItemKind::ToolCall { status: CallStatus::Executed { ok: true }, .. }));
        drop(history);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A delegated call whose task ended before arming an operation is not
    /// pending: pending calls are retained whole in every later window.
    #[test]
    fn a_delegation_which_never_armed_reports_its_end() {
        let facts = |aborted, park: Option<&str>, operation| shenko_store::intents::SubjectCallEvidence {
            kind: "delegation".into(), contract: "native".into(), dispatch_state: "ready".into(),
            result_ref: None, task_state: Some("pending".into()), task_revision: Some(1),
            task_aborted: aborted, task_park: park.map(str::to_owned), has_any_operation: operation, has_open_operation: false,
            in_active_branch: true, latest_reconciliation_state: None, memory_state: None,
            operation: None, task_result: None,
        };
        let status = |facts| subject_status(EntityId::new(), &facts);
        assert_eq!(status(facts(false, None, false)), CallStatus::Pending);
        assert_eq!(status(facts(true, Some("cancel_requested"), false)), CallStatus::Cancelled);
        assert_eq!(status(facts(true, Some("cancel_requested"), true)), CallStatus::Cancelled,
            "operations that ended do not keep a cancelled child pending");
        assert_eq!(status(facts(false, Some("handler_failed"), false)), CallStatus::Executed { ok: false });
        assert_eq!(status(facts(false, Some("handler_failed"), true)), CallStatus::Pending);
        assert_eq!(status(facts(false, Some("reconciling"), false)), CallStatus::Pending);
        let left_behind = shenko_store::intents::SubjectCallEvidence { in_active_branch: false,
            ..facts(false, Some("reconciling"), true) };
        assert_eq!(status(left_behind), CallStatus::Unknown, "nothing answers a call of an ancestor branch");
    }

    #[test]
    fn incremental_restore_spans_match_the_exact_unit_partition() {
        use crate::history::{CallStates, restore_spans, units};
        // A deterministic stream with orphan results, results before their
        // calls, duplicate identities, interleaved units, late results and
        // status refreshes of earlier occurrences, compared at every step.
        let statuses = [CallStatus::Pending, CallStatus::Executed { ok: true },
            CallStatus::Executed { ok: false }, CallStatus::Cancelled, CallStatus::Unknown,
            CallStatus::AcknowledgedUnknown];
        let mut seed = 0x2545_f491_u64;
        let mut next = |bound: u64| {
            seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % bound
        };
        let mut index = ProjectionIndex::default();
        let mut items: Vec<HistoryItem> = Vec::new();
        let (mut window, mut generation, mut baseline) = (EntityId::new(), 0, CallStates::new());
        for seq in 0..600_u64 {
            // Mostly settled facts, so a missed refresh or a missed later
            // occurrence changes the answer instead of hiding in an
            // unresolved unit.
            let status = if next(10) == 0 { statuses[next(6) as usize] } else { CallStatus::Executed { ok: true } };
            let call_id = format!("call-{}", next(60));
            let kind = if next(2) == 0 {
                ItemKind::ToolCall { call_id, tool: "fixture".into(), args_ref: "args".into(), status }
            } else {
                ItemKind::ToolResult { call_id, status }
            };
            let item = HistoryItem { readable_in_full: true, images: Vec::new(), native_tool: None, assistant_request: None, operation_id: None,
                conversation_key: None,
                at: ItemRef { seq, event_id: EntityId::new() }, kind, text: String::new(), tokens: 0 };
            index.index_occurrence(&item);
            index.calls.insert(seq, IndexedCall { scope: window, payload: Payload::default(), item: item.clone() });
            index.leaf = Some(seq);
            items.push(item);
            if next(4) == 0 {
                let (target, refreshed) = (next(seq + 1), statuses[next(6) as usize]);
                for kind in [&mut index.calls.get_mut(&target).unwrap().item.kind, &mut items[target as usize].kind] {
                    if let ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status } = kind {
                        *status = refreshed;
                        index.touched.insert(call_id.clone());
                        index.spans_dirty = true;
                    }
                }
            }
            if seq % 50 == 49 {
                // A newly committed window carries the facts it observed.
                (window, generation, baseline) = (EntityId::new(), generation + 1, CallStates::new());
                for item in &items {
                    if let ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status } = &item.kind {
                        baseline.entry(call_id.clone()).or_default().push((item.at.seq, *status));
                    }
                }
            }
            for unit in units(&items) {
                let span = (items[unit.start].at.seq, items[unit.end - 1].at.seq);
                assert!(items[unit].iter().all(|item| index.span_of(item.at.seq) == span), "unit {span:?} at {seq}");
            }
            assert_eq!(index.restore_spans(seq, CallBaseline::new(window, generation, &baseline)),
                restore_spans(&items, &baseline), "restore spans at {seq}");
        }
        let evaluated = index.restore_ids_evaluated;
        index.restore_spans(599, CallBaseline::new(window, generation, &baseline));
        assert_eq!(index.restore_ids_evaluated, evaluated, "a steady head compares nothing again");
    }

    #[test]
    fn e1_resolved_operation_clears_stale_unknown_and_acknowledged_while_preserving_uncertain() {
        use shenko_types::commit::CommitRef;
        use shenko_types::ids::{LedgerSeq, RecordRevision, TaskRevision};
        use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionRef};
        use shenko_types::operation::{
            AuthorityRef, EffectStatus, OperationContractRef, OperationOutcome, OperationRecord,
            OperationState,
        };
        use shenko_types::task::{TaskOutcome, TaskResult};

        let id = EntityId::new();
        let obj_ref = || ObjectRef {
            locator: "cas://in".into(),
            digest: Digest::blake3(b"in"),
            bytes: 2,
            media_type: "application/octet-stream".into(),
            store_namespace: "test".into(),
            codec: SchemaRef {
                name: "test".into(),
                major: 1,
                digest: Digest::blake3(b"test-schema"),
            },
        };
        let reader_ref = VersionRef {
            artifact: ArtifactRef {
                digest: Digest::blake3(b"reader"),
                locator: "builtin://reader".into(),
            },
            symbol: "reader".into(),
            schema: SchemaRef {
                name: "reader".into(),
                major: 1,
                digest: Digest::blake3(b"reader-schema"),
            },
        };
        let make_op = |state, outcome, conflict, effect| OperationRecord {
            record_schema_version: 1,
            operation_id: id,
            record_revision: RecordRevision(1),
            task_id: id,
            logical_key: "k".into(),
            operation_name: "send".into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: obj_ref(),
            input_digest: Digest::blake3(b"in"),
            contract_ref: OperationContractRef {
                plugin_id: EntityId::nil(),
                artifact_digest: Digest::blake3(b"a"),
                contract_digest: Digest::blake3(b"c"),
                receipt_reader_ref: reader_ref.clone(),
            },
            resource_bindings_ref: obj_ref(),
            authority_ref: AuthorityRef {
                delegation_id: id,
                delegation_revision: RecordRevision(1),
                decision_ref: id,
            },
            acceptance_predicate_ref: obj_ref(),
            retry_contract_ref: obj_ref(),
            checkpoint_scope_ref: None,
            state,
            outcome,
            outcome_conflict: conflict,
            effect_status: effect,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
            evidence_through: Some(CommitRef::new(EntityId::new(), LedgerSeq(2))),
        };
        let make_facts = |kind: &str, dispatch_state: &str, op: Option<OperationRecord>, ack: bool, terminal: bool| {
            let task_result = terminal.then(|| TaskResult {
                schema_version: 1,
                result_id: EntityId::new(),
                task_id: id,
                task_revision: TaskRevision(1),
                task_record_revision: RecordRevision(1),
                invocation_id: EntityId::new(),
                operation_id: id,
                receipt_id: EntityId::new(),
                outcome: TaskOutcome::Succeeded,
                result: None,
                evidence_ref: obj_ref(),
                commit_ref: CommitRef::new(EntityId::new(), LedgerSeq(3)),
            });
            shenko_store::intents::SubjectCallEvidence {
                kind: kind.into(),
                contract: "channel.publish/v1".into(),
                dispatch_state: dispatch_state.into(),
                result_ref: None,
                task_state: Some(if terminal { "terminal" } else { "running" }.into()),
                task_revision: Some(1),
                task_aborted: false,
                task_park: None,
                has_any_operation: op.is_some(),
                has_open_operation: false,
                in_active_branch: true,
                latest_reconciliation_state: ack.then(|| "acknowledged_unknown".into()),
                memory_state: None,
                operation: op,
                task_result,
            }
        };

        // K5: Definite E1 Resolved + Succeeded + Complete clears stale unknown & acknowledged.
        let resolved_ok = make_op(
            OperationState::Resolved,
            Some(OperationOutcome::Succeeded),
            false,
            EffectStatus::Complete,
        );
        assert_eq!(
            subject_status(id, &make_facts("publication", "unknown", Some(resolved_ok.clone()), false, false)),
            CallStatus::Executed { ok: true }
        );
        assert_eq!(
            subject_status(id, &make_facts("publication", "acknowledged", Some(resolved_ok.clone()), true, false)),
            CallStatus::Executed { ok: true }
        );

        // K5: Definite E1 Resolved + Failed + None clears stale unknown as failure.
        let resolved_fail = make_op(
            OperationState::Resolved,
            Some(OperationOutcome::Failed),
            false,
            EffectStatus::None,
        );
        assert_eq!(
            subject_status(id, &make_facts("publication", "unknown", Some(resolved_fail), false, false)),
            CallStatus::Executed { ok: false }
        );

        // K5: Uncertain outcomes (Reconciling, Partial, Unknown, conflict) MUST stay Unknown.
        for uncertain in [
            make_op(OperationState::Reconciling, None, false, EffectStatus::Unknown),
            make_op(OperationState::Resolved, Some(OperationOutcome::Failed), false, EffectStatus::Partial),
            make_op(OperationState::Resolved, Some(OperationOutcome::Succeeded), true, EffectStatus::Complete),
        ] {
            assert_eq!(
                subject_status(id, &make_facts("publication", "unknown", Some(uncertain), false, false)),
                CallStatus::Unknown
            );
        }

        // X11 acknowledged unknown stays AcknowledgedUnknown until definite E1 resolves it.
        let still_reconciling = make_op(OperationState::Reconciling, None, false, EffectStatus::Unknown);
        assert_eq!(
            subject_status(id, &make_facts("publication", "acknowledged", Some(still_reconciling), true, false)),
            CallStatus::AcknowledgedUnknown
        );

        // Delegation with stale unknown intent clears ONLY when T2 is also terminal with matching TaskResult.
        assert_eq!(
            subject_status(id, &make_facts("delegation", "unknown", Some(resolved_ok.clone()), false, true)),
            CallStatus::Executed { ok: true }
        );
        assert_eq!(
            subject_status(id, &make_facts("delegation", "unknown", Some(resolved_ok), false, false)),
            CallStatus::Unknown
        );
    }
}
