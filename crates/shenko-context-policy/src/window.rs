//! Committed windows and the commit transaction.
//!
//! A committed window records its decoder (policy id/version), source refs and
//! derivatives, so it can be materialized without the plugin that produced it.
//! Where the chain lives is a [`WindowLog`]: in-process, or the durable store.
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use shenko_types::ids::EntityId;

use crate::history::{
    CallBaseline, CallStates, CallStatus, HistoryItem, HistorySource, ItemKind, ItemRef, StorageError,
};
use crate::notes::NoteSource;
use crate::policy::{
    CostReport, Derivative, PreparedWindow, WINDOW_BODY_VERSION, WindowBase, WindowEntry,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommittedWindow {
    pub id: EntityId,
    pub generation: u64,
    /// Body format version. A body written by an older version still
    /// decodes (missing field -> 0); a newer version is refused by the
    /// reader instead of being guessed at.
    #[serde(default)]
    pub body_version: u32,
    /// None for genesis. A model rebind and the first window of a fork link
    /// the window they carry on from.
    pub base: Option<WindowBase>,
    pub policy_id: Option<String>,
    pub policy_version: Option<String>,
    pub entries: Vec<WindowEntry>,
    /// Raw seq/status facts at commit. Missing old-window baselines restore
    /// affected raw units instead of presenting stale execution outcomes.
    /// With `call_states_delta` this holds only the identities whose lists
    /// differ from the source window's effective baseline; read the
    /// effective baseline through [`WindowLedger`], never from this field.
    #[serde(default)]
    pub call_states: CallStates,
    /// `false` (every body before version 5, genesis, rebind roots and
    /// checkpoints): `call_states` is the complete baseline. `true`: each
    /// listed identity's list replaces that identity's list in the effective
    /// baseline of `base.source_window`; unlisted identities keep it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub call_states_delta: bool,
    pub derivatives: Vec<Derivative>,
    /// Raw events after this seq are appended verbatim when materialized.
    pub covers_through: Option<u64>,
    /// Model/template/encoder binding the window's input was built for.
    pub model_generation: u64,
    pub cost: CostReport,
}

/// What actually reaches the model for one entry. Equal identities produce
/// equal input; anything else (including an index into a different
/// derivative list) is a different input.
#[derive(PartialEq)]
enum InputIdentity<'a> {
    Raw(ItemRef, u32, Option<CallStatus>),
    Pointer(u64, u64, &'a str),
    Text(u64, u64, &'a str),
    Image(u64, u64, &'a str, &'a str),
    /// Range-free working state: same revision and same text is the same
    /// input; a new revision is a different one even when the text is equal.
    Note(u64, NoteSource, &'a str),
}

fn identities<'a>(
    entries: &'a [WindowEntry],
    derivatives: &'a [Derivative],
    history: &dyn HistorySource,
) -> Result<Vec<Option<InputIdentity<'a>>>, StorageError> {
    entries
        .iter()
        .map(|entry| match entry {
            WindowEntry::Verbatim { at, tokens } => {
                let item = history.read_event(at.event_id)?
                    .filter(|item| item.at == *at)
                    .ok_or_else(|| StorageError(format!("raw event {} is missing for prefix identity", at.event_id)))?;
                let status = match item.kind {
                    ItemKind::ToolCall { status, .. } | ItemKind::ToolResult { status, .. } => Some(status),
                    _ => None,
                };
                Ok(Some(InputIdentity::Raw(*at, *tokens, status)))
            }
            WindowEntry::Pointer { from, to, note, .. } => {
                Ok(Some(InputIdentity::Pointer(*from, *to, note)))
            }
            WindowEntry::Text { from, to, text, .. } => Ok(Some(InputIdentity::Text(*from, *to, text))),
            WindowEntry::Image { from, to, derivative, .. } => derivatives
                .get(*derivative)
                .map(|d| Some(InputIdentity::Image(*from, *to, &d.media_type, &d.blake3)))
                .ok_or_else(|| StorageError("window derivative missing for prefix identity".into())),
            WindowEntry::Note { revision, source, text, .. } => {
                Ok(Some(InputIdentity::Note(*revision, *source, text)))
            }
        })
        .collect()
}

impl CommittedWindow {
    /// `baseline` must be this window's effective call baseline, as
    /// [`WindowLedger`] resolves it.
    pub(crate) fn effective_entries(&self, history: &dyn HistorySource, baseline: CallBaseline<'_>)
        -> Result<Vec<WindowEntry>, StorageError> {
        if baseline.window() != self.id {
            return Err(StorageError(format!(
                "window {} was given the call baseline of {}", self.id, baseline.window())));
        }
        let entries = self.materialize(history)?;
        // A verbatim window already resolves current execution status when
        // each visible event is read; only lossy ranges need rehydration.
        let lossy: Vec<_> = entries.iter().filter_map(|entry| lossy_range(entry).transpose())
            .collect::<Result<_, _>>()?;
        if lossy.is_empty() { return Ok(entries); }
        // Only units that hold a call whose facts moved since this window was
        // cut (or that is still unresolved) come back, and only where they
        // overlap a lossy range. Numeric endpoints keep all ordinary and
        // interleaved events inside the indivisible unit.
        let restore_ranges: Vec<(u64, u64)> = match history.leaf_seq()? {
            Some(leaf) => history.call_restore_spans(leaf, baseline)?,
            None => Vec::new(),
        }.into_iter().filter(|(from, to)| lossy.iter().any(|(start, end)| from <= end && to >= start))
            .collect();
        if restore_ranges.is_empty() { return Ok(entries); }
        let mut fetch_ranges = coalesce(restore_ranges.clone());
        loop {
            let mut expanded = fetch_ranges.clone();
            expanded.extend(lossy.iter().copied().filter(|(from, to)|
                fetch_ranges.iter().any(|(start, end)| from <= end && to >= start)));
            let expanded = coalesce(expanded);
            if expanded == fetch_ranges { break; }
            fetch_ranges = expanded;
        }
        let mut raw = Vec::new();
        for (from, to) in fetch_ranges { raw.extend(history.read_range(from, to)?); }
        let restore: BTreeSet<_> = raw.iter().filter(|item|
            restore_ranges.iter().any(|(from, to)| *from <= item.at.seq && item.at.seq <= *to)
        ).map(|item| item.at.seq).collect();
        rehydrate(entries, &raw, &restore)
    }
}

impl CommittedWindow {
    pub fn genesis() -> Self {
        Self {
            id: EntityId::new(),
            generation: 0,
            body_version: WINDOW_BODY_VERSION,
            base: None,
            policy_id: None,
            policy_version: None,
            entries: Vec::new(),
            call_states: BTreeMap::new(),
            call_states_delta: false,
            derivatives: Vec::new(),
            covers_through: None,
            model_generation: 0,
            cost: CostReport::default(),
        }
    }

    /// The model-visible sequence now: stored entries plus every raw event
    /// that arrived after the window was cut.
    pub fn materialize(&self, history: &dyn HistorySource) -> Result<Vec<WindowEntry>, StorageError> {
        let mut out = self.entries.clone();
        let from = self.covers_through.map_or(0, |seq| seq + 1);
        if let Some(leaf) = history.leaf_seq()? {
            if from <= leaf {
                out.extend(
                    history
                        .read_range(from, leaf)?
                        .into_iter()
                        .map(|item| WindowEntry::Verbatim { at: item.at, tokens: item.tokens }),
                );
            }
        }
        Ok(out)
    }
}

/// Structural admission of a window's entries.
///
/// The only rule that is not already expressed by the entry types themselves
/// is the notebook: one window carries at most one authored note, so a
/// committed input can never mix two journal revisions. A clearing revision
/// is not a note — it is the absence of one — and an empty note is a clear
/// that was written as a replacement. Commit and every body reader run this,
/// so neither a strategy nor an edited body can present a mixed notebook.
pub(crate) fn validate_entries(entries: &[WindowEntry]) -> Result<(), StorageError> {
    let mut note: Option<u64> = None;
    for entry in entries {
        let WindowEntry::Note { revision, source, text, .. } = entry else { continue };
        if let Some(first) = note {
            return Err(StorageError(format!(
                "window carries notebook revisions {first} and {revision}; one input shows one revision"
            )));
        }
        if *source == NoteSource::Reset {
            return Err(StorageError(
                "a clearing revision is not a window note; the clearing is the absence of one".into(),
            ));
        }
        if text.trim().is_empty() {
            return Err(StorageError(format!(
                "window note revision {revision} is empty; clear the notebook instead"
            )));
        }
        note = Some(*revision);
    }
    Ok(())
}

/// The committed body as the durable log stores it: every field except
/// derivative payloads, which are stored and verified beside it.
pub(crate) fn encode_body(window: &CommittedWindow) -> Result<String, StorageError> {
    let body = CommittedWindow { derivatives: Vec::new(), ..window.clone() };
    serde_json::to_string(&body).map_err(|error| StorageError(error.to_string()))
}

/// A body that folds over its source names that source, and only a body
/// format that knows the marker can carry it.
pub(crate) fn validate_call_states(window: &CommittedWindow) -> Result<(), StorageError> {
    if window.call_states_delta && (window.base.is_none() || window.body_version < 5) {
        return Err(StorageError(format!(
            "window {} carries a call-state delta without a version 5 base to fold over", window.id
        )));
    }
    Ok(())
}

fn call_states(items: &[HistoryItem]) -> CallStates {
    let mut states = BTreeMap::new();
    for item in items {
        match &item.kind {
            ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status } => {
                states.entry(call_id.clone()).or_insert_with(Vec::new).push((item.at.seq, *status));
            }
            _ => {}
        }
    }
    states
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum CommitError {
    #[error("window was prepared against {prepared}, but {current} is current")]
    StaleSource { prepared: EntityId, current: EntityId },
    #[error("model generation moved from {prepared} to {current}")]
    ModelGenerationChanged { prepared: u64, current: u64 },
    #[error("policy {policy} epoch {epoch} is no longer installed")]
    StalePolicy { policy: String, epoch: u64 },
    #[error("prepared leaf {prepared} is ahead of the history leaf {leaf:?}")]
    LeafAhead { prepared: u64, leaf: Option<u64> },
    #[error(transparent)]
    Storage(#[from] StorageError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowAppend {
    Appended,
    SourceChanged,
    ModelGenerationChanged { current: u64 },
}

/// Durable home of one scope's window chain. The ledger validates; the log
/// stores and enforces the head compare-and-append, so two writers cannot
/// both extend the same head.
pub trait WindowLog: Send + Sync {
    /// The branch/scope this chain belongs to. A prepared window is bound to
    /// it, so a window prepared for one branch can never be committed into
    /// another branch's chain.
    fn scope_id(&self) -> EntityId;
    /// Current head; an empty log creates and returns its genesis window.
    fn head(&self) -> Result<CommittedWindow, StorageError>;
    /// Identity of the current head, when it can be read without the body.
    /// `None` means the log cannot tell cheaply; the ledger then reads `head`.
    fn head_id(&self) -> Result<Option<EntityId>, StorageError> {
        Ok(None)
    }
    /// Every committed window, oldest first; none is ever discarded.
    fn all(&self) -> Result<Vec<CommittedWindow>, StorageError>;
    /// The committed window with the highest generation below `before`, with
    /// the byte length of its stored body (every field but derivative
    /// payloads), or `None` when there is none. The ledger folds delta call
    /// states through this one window at a time, so nothing older than the
    /// nearest complete body is read or decoded. The default reads the whole
    /// chain; a durable log should read the one row.
    fn older(&self, before: u64) -> Result<Option<(CommittedWindow, usize)>, StorageError> {
        let Some(window) = self.all()?.into_iter().rev().find(|window| window.generation < before) else {
            return Ok(None);
        };
        let len = encode_body(&window)?.len();
        Ok(Some((window, len)))
    }
    /// Atomically append while both the source head and model generation match.
    fn append(
        &self,
        expected: EntityId,
        expected_model_generation: u64,
        window: &CommittedWindow,
    ) -> Result<WindowAppend, StorageError>;
    fn model_generation(&self) -> Result<u64, StorageError>;
    fn model_profile(&self) -> Result<Option<(u64, String)>, StorageError>;
    fn rebind_model(&self, generation: u64, profile_digest: &str) -> Result<(), StorageError>;
    /// The highest installation epoch any committed window of this chain was
    /// prepared under. A new installation starts above it, so a window
    /// prepared by an earlier process can never commit.
    fn max_policy_epoch(&self) -> Result<u64, StorageError>;
}

/// In-process log for strategies and tests without a durable store.
pub struct MemoryWindowLog {
    scope_id: EntityId,
    state: Mutex<(Vec<CommittedWindow>, u64, Option<String>)>,
}

impl Default for MemoryWindowLog {
    fn default() -> Self {
        Self {
            scope_id: EntityId::new(),
            state: Mutex::new((vec![CommittedWindow::genesis()], 0, None)),
        }
    }
}

impl WindowLog for MemoryWindowLog {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn head(&self) -> Result<CommittedWindow, StorageError> {
        Ok(self.state.lock().0.last().cloned().expect("log always has genesis"))
    }

    fn all(&self) -> Result<Vec<CommittedWindow>, StorageError> {
        Ok(self.state.lock().0.clone())
    }

    fn append(
        &self,
        expected: EntityId,
        expected_model_generation: u64,
        window: &CommittedWindow,
    ) -> Result<WindowAppend, StorageError> {
        let mut state = self.state.lock();
        if state.0.last().map(|w| w.id) != Some(expected) {
            return Ok(WindowAppend::SourceChanged);
        }
        if state.1 != expected_model_generation {
            return Ok(WindowAppend::ModelGenerationChanged { current: state.1 });
        }
        state.0.push(window.clone());
        Ok(WindowAppend::Appended)
    }

    fn model_generation(&self) -> Result<u64, StorageError> {
        Ok(self.state.lock().1)
    }

    fn model_profile(&self) -> Result<Option<(u64, String)>, StorageError> {
        let state = self.state.lock();
        Ok(state.2.as_ref().map(|profile| (state.1, profile.clone())))
    }

    fn rebind_model(&self, generation: u64, profile_digest: &str) -> Result<(), StorageError> {
        let mut state = self.state.lock();
        if state.1 == generation && state.2.as_deref() == Some(profile_digest) {
            return Ok(());
        }
        if generation <= state.1 || profile_digest.is_empty() {
            return Err(StorageError("model generation and profile must advance together".into()));
        }
        let previous = state.0.last().expect("log always has genesis");
        let next = previous.rebound(generation);
        state.0.push(next);
        state.1 = generation;
        state.2 = Some(profile_digest.to_owned());
        Ok(())
    }

    fn max_policy_epoch(&self) -> Result<u64, StorageError> {
        Ok(self
            .state
            .lock()
            .0
            .iter()
            .filter_map(|window| window.base.as_ref().map(|base| base.policy_epoch))
            .max()
            .unwrap_or(0))
    }
}

/// The effective call baseline of a delta window, folded over its source
/// chain, with the figures the checkpoint rule reads.
pub(crate) struct FoldedBaseline {
    window: EntityId,
    states: CallStates,
    /// Serialized length of the nearest complete body's `call_states`.
    complete_len: usize,
    /// Stored body bytes of every delta window since that complete body,
    /// this one included.
    chain_bytes: usize,
}

/// A window's effective call baseline: its own complete map, or a fold.
pub(crate) enum Baseline<'w> {
    Complete(&'w CallStates),
    Folded(Arc<FoldedBaseline>),
}

impl Baseline<'_> {
    pub(crate) fn states(&self) -> &CallStates {
        match self {
            Self::Complete(states) => states,
            Self::Folded(folded) => &folded.states,
        }
    }
}

fn encoded_len(states: &CallStates) -> Result<usize, StorageError> {
    serde_json::to_vec(states).map(|bytes| bytes.len()).map_err(|error| StorageError(error.to_string()))
}

pub struct WindowLedger {
    log: Arc<dyn WindowLog>,
    /// Serializes this process's validate-then-append; the log's
    /// compare-and-append covers any other writer.
    commit: Mutex<()>,
    /// The last head this ledger decoded. Committed windows are immutable
    /// and their identities unique, so it stays valid while the log's head
    /// identity is unchanged; every read still asks the log for that identity.
    head: Mutex<Option<Arc<CommittedWindow>>>,
    /// The last delta window this ledger folded, by identity. A committed
    /// window and its source chain never change, so the fold stays valid.
    folded: Mutex<Option<Arc<FoldedBaseline>>>,
}

impl Default for WindowLedger {
    fn default() -> Self {
        Self::new(Arc::new(MemoryWindowLog::default()))
    }
}

impl WindowLedger {
    pub fn new(log: Arc<dyn WindowLog>) -> Self {
        Self { log, commit: Mutex::new(()), head: Mutex::new(None), folded: Mutex::new(None) }
    }

    /// What the model sees for `window` now, with its call states resolved
    /// against the effective baseline of this chain.
    pub fn project(&self, window: &CommittedWindow, history: &dyn HistorySource)
        -> Result<Vec<Projected>, StorageError> {
        let baseline = self.baseline(window)?;
        window.project(history, CallBaseline::new(window.id, window.generation, baseline.states()))
    }

    pub(crate) fn effective_entries(&self, window: &CommittedWindow, history: &dyn HistorySource)
        -> Result<Vec<WindowEntry>, StorageError> {
        let baseline = self.baseline(window)?;
        window.effective_entries(history, CallBaseline::new(window.id, window.generation, baseline.states()))
    }

    /// The complete call baseline `window` stands for. A complete body is
    /// its own baseline. A delta body folds over its source chain back to
    /// the nearest complete body; a missing or mismatched predecessor is a
    /// storage error, never an empty baseline (which would restore every
    /// unit) or a guessed one (which could hide a changed call).
    pub(crate) fn baseline<'w>(&self, window: &'w CommittedWindow) -> Result<Baseline<'w>, StorageError> {
        if !window.call_states_delta {
            return Ok(Baseline::Complete(&window.call_states));
        }
        let cached = self.folded.lock().clone();
        if let Some(folded) = cached.as_ref().filter(|folded| folded.window == window.id) {
            return Ok(Baseline::Folded(Arc::clone(folded)));
        }
        let missing = |what: String| StorageError(format!(
            "window {} folds its call states over {what}; its baseline cannot be read", window.id));
        let mut expected = window.base.as_ref().map(|base| base.source_window)
            .ok_or_else(|| missing("no source window".into()))?;
        let mut chain_bytes = encode_body(window)?.len();
        let mut before = window.generation;
        // Delta maps newest first, applied oldest first over the base.
        let mut deltas: Vec<CallStates> = Vec::new();
        let (mut states, complete_len) = loop {
            if let Some(folded) = cached.as_ref().filter(|folded| folded.window == expected) {
                chain_bytes += folded.chain_bytes;
                break (folded.states.clone(), folded.complete_len);
            }
            // One window per step: the walk stops at the nearest complete
            // body, and nothing older is read or decoded.
            let Some((mut older, len)) = self.log.older(before)? else {
                return Err(missing(format!("{expected}, which is not in the chain")));
            };
            if older.id != expected {
                return Err(missing(format!("{expected}, but generation {} holds {}", older.generation, older.id)));
            }
            before = older.generation;
            if !older.call_states_delta {
                let complete_len = encoded_len(&older.call_states)?;
                break (std::mem::take(&mut older.call_states), complete_len);
            }
            chain_bytes += len;
            expected = older.base.as_ref().map(|base| base.source_window)
                .ok_or_else(|| missing(format!("{}, a delta without a source", older.id)))?;
            deltas.push(std::mem::take(&mut older.call_states));
        };
        for delta in deltas.into_iter().rev() {
            states.extend(delta);
        }
        states.extend(window.call_states.iter().map(|(id, list)| (id.clone(), list.clone())));
        let folded = Arc::new(FoldedBaseline { window: window.id, states, complete_len, chain_bytes });
        *self.folded.lock() = Some(Arc::clone(&folded));
        Ok(Baseline::Folded(folded))
    }

    /// Store `window`'s complete `call_states` as a delta against its
    /// source's effective baseline when that is exact and the chain is still
    /// short; otherwise keep the complete body as a checkpoint. A delta is
    /// written only while the delta bodies since the last complete body,
    /// this one included, stay below that body's `call_states` bytes, so a
    /// cold fold reads at most about twice one complete baseline.
    fn represent(window: &mut CommittedWindow, source: &Baseline<'_>)
        -> Result<Option<FoldedBaseline>, StorageError> {
        let src = source.states();
        // A delta can replace lists but cannot remove an identity. Raw
        // history is append-only, so this only guards the representation.
        if src.keys().any(|id| !window.call_states.contains_key(id)) {
            return Ok(None);
        }
        let (complete_len, chain_bytes) = match source {
            Baseline::Complete(states) => (encoded_len(states)?, 0),
            Baseline::Folded(folded) => (folded.complete_len, folded.chain_bytes),
        };
        let delta: CallStates = window.call_states.iter()
            .filter(|(id, list)| src.get(*id) != Some(*list))
            .map(|(id, list)| (id.clone(), list.clone()))
            .collect();
        let states = std::mem::replace(&mut window.call_states, delta);
        window.call_states_delta = true;
        let chain_bytes = chain_bytes + encode_body(window)?.len();
        if chain_bytes >= complete_len {
            window.call_states = states;
            window.call_states_delta = false;
            return Ok(None);
        }
        Ok(Some(FoldedBaseline { window: window.id, states, complete_len, chain_bytes }))
    }

    /// Applies the same limit to the successor of a rebind, which repeats the
    /// call facts of its source: without it each rebind would add one more
    /// body that a cold fold has to read.
    pub(crate) fn bound_rebind(&self, source: &CommittedWindow, next: &mut CommittedWindow) -> Result<(), StorageError> {
        if !next.call_states_delta { return Ok(()); }
        let source = self.baseline(source)?;
        next.call_states = source.states().clone();
        next.call_states_delta = false;
        Self::represent(next, &source).map(drop)
    }

    /// The committed head. The request path reads it several times per
    /// step; its body carries every call state of the branch, so it is
    /// decoded once per head identity instead of once per read.
    pub fn current(&self) -> Result<Arc<CommittedWindow>, StorageError> {
        if let Some(id) = self.log.head_id()?
            && let Some(head) = self.head.lock().as_ref().filter(|head| head.id == id)
        {
            return Ok(Arc::clone(head));
        }
        let head = Arc::new(self.log.head()?);
        *self.head.lock() = Some(Arc::clone(&head));
        Ok(head)
    }

    /// Every committed window, oldest first; none is ever discarded.
    pub fn all(&self) -> Result<Vec<CommittedWindow>, StorageError> {
        self.log.all()
    }

    pub fn model_generation(&self) -> Result<u64, StorageError> {
        self.log.model_generation()
    }

    pub fn model_profile(&self) -> Result<Option<(u64, String)>, StorageError> {
        self.log.model_profile()
    }

    /// Record a rebind by appending the window of the new binding in the same
    /// transaction. Windows prepared for the old binding cannot commit.
    pub fn rebind_model(&self, generation: u64, profile_digest: &str) -> Result<(), StorageError> {
        self.log.rebind_model(generation, profile_digest)
    }

    /// The branch/scope this chain belongs to.
    pub fn scope_id(&self) -> EntityId {
        self.log.scope_id()
    }

    /// The highest installation epoch used by a committed window of this
    /// chain. A new installation starts above it.
    pub fn max_policy_epoch(&self) -> Result<u64, StorageError> {
        self.log.max_policy_epoch()
    }

    /// Verify the base still holds and commit atomically. Events appended after
    /// the prepared leaf stay visible because materialization carries them.
    pub fn commit(
        &self,
        prepared: PreparedWindow,
        history: &dyn HistorySource,
    ) -> Result<CommittedWindow, CommitError> {
        let _serial = self.commit.lock();
        let current = self.log.head()?;
        if prepared.base.source_window != current.id {
            return Err(CommitError::StaleSource {
                prepared: prepared.base.source_window,
                current: current.id,
            });
        }
        let model_generation = self.log.model_generation()?;
        if prepared.base.model_generation != model_generation {
            return Err(CommitError::ModelGenerationChanged {
                prepared: prepared.base.model_generation,
                current: model_generation,
            });
        }
        let leaf = history.leaf_seq()?;
        if leaf.is_none_or(|leaf| prepared.base.leaf_seq > leaf) {
            return Err(CommitError::LeafAhead { prepared: prepared.base.leaf_seq, leaf });
        }

        // The complete baseline at the worker-observed leaf, exactly as
        // before delta bodies; only its stored representation changes below.
        let call_states = call_states(&history.call_items(prepared.base.leaf_seq)?);
        let source = self.baseline(&current)?;
        let previous = current.effective_entries(history,
            CallBaseline::new(current.id, current.generation, source.states()))?;
        let mut window = CommittedWindow {
            id: EntityId::new(),
            generation: current.generation + 1,
            body_version: WINDOW_BODY_VERSION,
            base: Some(prepared.base),
            policy_id: Some(prepared.policy.id),
            policy_version: Some(prepared.policy.version),
            entries: prepared.entries,
            call_states,
            call_states_delta: false,
            derivatives: prepared.derivatives,
            covers_through: Some(prepared.base.leaf_seq),
            model_generation: prepared.base.model_generation,
            cost: prepared.cost,
        };
        // A window that mixes two notebook revisions is not a window of this
        // branch: refuse it before it becomes a committed input.
        validate_entries(&window.entries)?;
        let next = window.effective_entries(history,
            CallBaseline::new(window.id, window.generation, &window.call_states))?;
        // Reusable only when the binding is unchanged and the final input of
        // each leading entry is identical, derivative bytes included.
        let crossed_model_generation = current.base.as_ref()
            .is_some_and(|base| base.model_generation != current.model_generation);
        let reused: u32 = if !crossed_model_generation && current.model_generation == window.model_generation {
            identities(&previous, &current.derivatives, history)?
                .into_iter()
                .zip(identities(&next, &window.derivatives, history)?)
                .zip(&next)
                .take_while(|((a, b), _)| a.is_some() && a == b)
                .map(|(_, entry)| entry.tokens())
                .sum()
        } else {
            0
        };
        let total: u32 = next.iter().map(WindowEntry::tokens).sum();
        window.cost.reusable_prefix_tokens = reused;
        window.cost.recompute_tokens = total - reused;
        window.cost.raw_events_covered = covered_raw_events(&window.entries);
        window.cost.open_calls = open_calls(&window.call_states);
        if window.cost.kv_accounting.is_empty() {
            window.cost.kv_accounting = KV_ACCOUNTING.to_string();
        }
        // Every other field is final: the body measured here is the body stored.
        let folded = Self::represent(&mut window, &source)?;
        match self.log.append(current.id, window.model_generation, &window)? {
            WindowAppend::Appended => {
                if let Some(folded) = folded {
                    *self.folded.lock() = Some(Arc::new(folded));
                }
                Ok(window)
            }
            WindowAppend::SourceChanged => {
                let current = self.log.head()?.id;
                Err(CommitError::StaleSource { prepared: prepared.base.source_window, current })
            }
            WindowAppend::ModelGenerationChanged { current } => {
                Err(CommitError::ModelGenerationChanged { prepared: window.model_generation, current })
            }
        }
    }
}

/// How the KV figure of a committed window was obtained. It is an input
/// identity bound estimate, never a backend cache-hit measurement.
pub const KV_ACCOUNTING: &str = "input-identity bound prefix reuse estimate (same raw event, derived text and derivative bytes under the same model/template/encoder generation); not a backend cache-hit measurement";

/// How many distinct raw events the window's entries stand for. The raw
/// events themselves stay in the store and stay readable.
///
/// A [`WindowEntry::Note`] stands for no raw event: counting it would claim
/// coverage of a range it never names.
fn covered_raw_events(entries: &[WindowEntry]) -> u64 {
    let mut covered = BTreeSet::new();
    for entry in entries {
        match entry {
            WindowEntry::Verbatim { at, .. } => {
                covered.insert(at.seq);
            }
            WindowEntry::Pointer { from, to, .. }
            | WindowEntry::Text { from, to, .. }
            | WindowEntry::Image { from, to, .. } => {
                for seq in *from..=*to {
                    covered.insert(seq);
                }
            }
            WindowEntry::Note { .. } => {}
        }
    }
    covered.len() as u64
}

/// How many calls the committed window still shows as actively pending
/// (`Pending`) and therefore retained verbatim as whole units.
///
/// The durable fact is the call-state baseline the window committed with;
/// this count is derived from it, so it never becomes a second truth about
/// which calls are open.
fn open_calls(states: &CallStates) -> u32 {
    states
        .values()
        .filter_map(|entries| entries.last().map(|(_, status)| *status))
        .filter(|status| status.requires_verbatim())
        .count() as u32
}

/// One model-visible element of a window, provider-neutral. Mapping these to
/// a provider's message/part wire format (roles, tool messages, image parts)
/// belongs to the inference binding, not to the policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Projected {
    /// A raw event, with its kind and ledger status exactly as recorded.
    Event(HistoryItem),
    /// Window-produced text (pointer notes, derived text), never raw truth.
    Note { from: u64, to: u64, text: String },
    /// A rendered frame; a lossy derivative of the given raw range.
    Frame { from: u64, to: u64, tokens: u32, media_type: String, bytes: Arc<[u8]> },
    /// The branch's authored working notebook. It has no raw range: the text
    /// is working state written while working, so it is neither a raw event
    /// nor a derivative of one.
    WorkingNote { revision: u64, source: NoteSource, text: String },
}

impl CommittedWindow {
    pub(crate) fn is_uncut(&self) -> bool {
        self.entries.is_empty() && self.covers_through.is_none() && !self.call_states_delta
    }

    /// Whether a strategy cut this window for this branch and binding. One
    /// that a rebind or a fork carried on names the same strategy, but
    /// nothing was prepared for the current input.
    pub fn is_adopted(&self) -> bool {
        self.policy_id.is_some() && self.generation > 0
            && self.base.as_ref().is_some_and(|base| base.model_generation == self.model_generation)
    }

    /// Pictures and their charge belong to the model that they were made
    /// for. Text, pointers and raw events read the same for every model.
    pub(crate) fn holds_images(&self) -> bool {
        self.entries.iter().any(|entry| matches!(entry, WindowEntry::Image { .. }))
    }

    /// The window that follows this one in its chain when the prompt, the
    /// tools or the model change. The cut stays: without it the next request
    /// would be built from the whole raw history again. A window with images
    /// has no such successor and the raw history is the input.
    pub(crate) fn rebound(&self, model_generation: u64) -> Self {
        let mut next = if self.is_uncut() || self.holds_images() { Self::genesis() } else {
            // Nothing was compared again, so the call facts stay those of the source.
            Self { call_states: CallStates::new(), call_states_delta: true, ..self.carried() }
        };
        next.base = Some(self.as_base());
        next.generation = self.generation + 1;
        next.model_generation = model_generation;
        next
    }

    /// The first window of a branch that continues the history this window
    /// was cut from. `states` is the complete baseline of this window.
    pub(crate) fn forked(&self, states: CallStates) -> Self {
        Self { base: Some(self.as_base()), generation: 0, model_generation: 0,
            call_states: states, call_states_delta: false, ..self.carried() }
    }

    fn as_base(&self) -> WindowBase {
        WindowBase { source_window: self.id, leaf_seq: self.covers_through.unwrap_or(0),
            model_generation: self.model_generation, policy_epoch: 0 }
    }

    fn carried(&self) -> Self {
        let mut next = Self { id: EntityId::new(), body_version: WINDOW_BODY_VERSION, ..self.clone() };
        next.cost.model_calls = 0;
        next.cost.reusable_prefix_tokens = 0;
        next.cost.recompute_tokens = next.entries.iter().map(WindowEntry::tokens).sum();
        next
    }

    /// Resolve the materialized window into what the model actually sees.
    /// A raw event or frame that cannot be resolved fails the projection:
    /// a context silently missing part of the record is not a valid input.
    /// Callers outside this crate project through [`WindowLedger::project`],
    /// which resolves the effective call baseline.
    pub(crate) fn project(&self, history: &dyn HistorySource, baseline: CallBaseline<'_>)
        -> Result<Vec<Projected>, StorageError> {
        // Before the first cut there are no stored event pointers to verify.
        // Keep the canonical rows from this read instead of reducing them to
        // IDs and issuing one point read per row against a later snapshot.
        if self.is_uncut() && baseline.window() == self.id {
            return Ok(crate::registry::raw_items(history)?.into_iter().map(Projected::Event).collect());
        }
        let entries = self.effective_entries(history, baseline)?;
        entries.into_iter().map(|entry| match entry {
                WindowEntry::Verbatim { at, .. } => history
                    .read_event(at.event_id)?
                    .filter(|item| item.at == at)
                    .map(Projected::Event)
                    .ok_or_else(|| StorageError(format!("raw event {} at seq {} is missing", at.event_id, at.seq))),
                WindowEntry::Pointer { from, to, note: text, .. } | WindowEntry::Text { from, to, text, .. } => {
                    Ok(Projected::Note { from, to, text })
                }
                WindowEntry::Note { revision, source, text, .. } => {
                    Ok(Projected::WorkingNote { revision, source, text })
                }
                WindowEntry::Image { from, to, derivative, tokens } => self
                    .derivatives
                    .get(derivative)
                    .map(|d| Projected::Frame { from, to, tokens, media_type: d.media_type.clone(), bytes: Arc::from(d.bytes.as_slice()) })
                    .ok_or_else(|| StorageError(format!("window {} lacks derivative {derivative}", self.id))),
            })
            .collect()
    }
}

fn emit_raw(
    out: &mut Vec<WindowEntry>, emitted: &mut BTreeSet<u64>, raw: &[HistoryItem], from: u64, to: u64,
) -> Result<(), StorageError> {
    let expected = to.checked_sub(from).and_then(|span| span.checked_add(1))
        .ok_or_else(|| StorageError(format!("invalid raw range {from}..={to}")))?;
    let mut found = 0u64;
    for item in raw.iter().filter(|item| from <= item.at.seq && item.at.seq <= to) {
        found += 1;
        if emitted.insert(item.at.seq) {
            out.push(WindowEntry::Verbatim { at: item.at, tokens: item.tokens });
        }
    }
    if found != expected {
        return Err(StorageError(format!("raw range {from}..={to} is incomplete")));
    }
    Ok(())
}

fn lossy_range(entry: &WindowEntry) -> Result<Option<(u64, u64)>, StorageError> {
    let range = match entry {
        WindowEntry::Verbatim { .. } => return Ok(None),
        // A note has no range to restore: it is branch working state, and
        // rehydrating a raw range must not withdraw what the model wrote
        // about the whole branch.
        WindowEntry::Note { .. } => return Ok(None),
        WindowEntry::Pointer { from, to, .. } | WindowEntry::Text { from, to, .. }
        | WindowEntry::Image { from, to, .. } => (*from, *to),
    };
    if range.0 > range.1 {
        return Err(StorageError(format!("invalid lossy range {}..={}", range.0, range.1)));
    }
    Ok(Some(range))
}

fn coalesce(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
    for (from, to) in ranges {
        if let Some(last) = out.last_mut() {
            if from <= last.1 {
                last.1 = last.1.max(to);
                continue;
            }
        }
        out.push((from, to));
    }
    out
}

/// Coalesce every overlapping pointer/text/frame range before restoring.
/// Otherwise an interior call would be emitted before the older frame prefix.
fn rehydrate(
    entries: Vec<WindowEntry>, raw: &[HistoryItem], restore: &BTreeSet<u64>,
) -> Result<Vec<WindowEntry>, StorageError> {
    let mut groups = Vec::new();
    for entry in &entries {
        if let Some((from, to)) = lossy_range(entry)? {
            if restore.range(from..=to).any(|_| true) {
                groups.push((from, to));
            }
        }
    }
    groups = coalesce(groups);
    while !groups.is_empty() {
        let mut expanded = groups.clone();
        for entry in &entries {
            if let Some(range) = lossy_range(entry)? {
                if groups.iter().any(|(from, to)| range.0 <= *to && range.1 >= *from) {
                    expanded.push(range);
                }
            }
        }
        expanded = coalesce(expanded);
        if expanded == groups {
            break;
        }
        groups = expanded;
    }
    let mut out = Vec::with_capacity(entries.len() + restore.len());
    let mut emitted = BTreeSet::new();
    let mut emitted_groups = BTreeSet::new();
    for entry in entries {
        match entry {
            WindowEntry::Verbatim { at, tokens } => {
                if groups.iter().any(|(from, to)| *from <= at.seq && at.seq <= *to) {
                    continue;
                }
                if restore.contains(&at.seq) {
                    emit_raw(&mut out, &mut emitted, raw, at.seq, at.seq)?;
                } else if !emitted.contains(&at.seq) {
                    out.push(WindowEntry::Verbatim { at, tokens });
                }
            }
            entry @ (WindowEntry::Pointer { .. } | WindowEntry::Text { .. } | WindowEntry::Image { .. }) => {
                let (from, to) = lossy_range(&entry)?.expect("lossy entry has a range");
                if let Some(index) = groups.iter().position(|(start, end)| *start <= from && to <= *end) {
                    if emitted_groups.insert(index) {
                        emit_raw(&mut out, &mut emitted, raw, groups[index].0, groups[index].1)?;
                    }
                } else {
                    out.push(entry);
                }
            }
            // Restoring raw events cannot withdraw or duplicate branch
            // working state: the note does not stand for any of them.
            entry @ WindowEntry::Note { .. } => out.push(entry),
        }
    }
    if let Some(missing) = restore.iter().find(|seq| !emitted.contains(seq)) {
        return Err(StorageError(format!("changed call requires missing raw seq {missing}")));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{estimate_tokens, CostReport, MemoryHistory, PolicyManifest, PreparedWindow};

    #[test]
    fn borrowed_call_comparison_preserves_order_multiplicity_and_uncertainty() {
        let history = MemoryHistory::new();
        for (call_id, status) in [
            ("settled", CallStatus::Executed { ok: true }),
            ("pending", CallStatus::Pending),
            ("unknown", CallStatus::Unknown),
            ("ack_unknown", CallStatus::AcknowledgedUnknown),
            ("cancelled", CallStatus::Cancelled),
            ("failed", CallStatus::Executed { ok: false }),
        ] {
            history.append(ItemKind::ToolCall {
                call_id: call_id.into(), tool: "native".into(), args_ref: "args".into(), status,
            }, "call", 2);
            history.append(ItemKind::ToolResult { call_id: call_id.into(), status }, "result", 2);
        }
        // The original rule resolves by any resolved call/result of this id,
        // including mixed or repeated metadata; this optimization cannot
        // silently replace that rule with last-status or pair-count inference.
        history.append(ItemKind::ToolResult {
            call_id: "pending".into(), status: CallStatus::Executed { ok: true },
        }, "late result", 2);
        history.append(ItemKind::ToolResult {
            call_id: "orphan".into(), status: CallStatus::Unknown,
        }, "orphan", 2);
        let items = history.snapshot();
        let original = call_states(&items);
        let mut baselines = vec![original.clone(), BTreeMap::new()];
        let mut reordered = original.clone();
        reordered.get_mut("settled").unwrap().reverse();
        baselines.push(reordered);
        let mut shorter = original.clone();
        shorter.get_mut("failed").unwrap().pop();
        baselines.push(shorter);
        let mut longer = original.clone();
        longer.get_mut("cancelled").unwrap().push((100, CallStatus::Cancelled));
        baselines.push(longer);
        let mut different = original.clone();
        different.get_mut("settled").unwrap()[0].1 = CallStatus::Unknown;
        baselines.push(different);
        for baseline in baselines {
            let mut expected = crate::history::unresolved_calls(&items);
            for (id, states) in &original {
                if baseline.get(id) != Some(states) { expected.insert(id.clone()); }
            }
            let actual = crate::history::calls_requiring_restore(&items, &baseline);
            assert_eq!(actual.into_iter().collect::<BTreeSet<_>>(),
                expected.iter().map(String::as_str).collect::<BTreeSet<_>>());
        }
    }

    /// Committed bodies carry only the calls that changed since their source
    /// window until the delta bytes reach one complete baseline; every fold
    /// equals the complete map the commit observed, and projection is the
    /// projection of that complete body.
    #[test]
    fn delta_bodies_fold_to_the_observed_baseline_and_checkpoint() {
        struct CountingLog { inner: MemoryWindowLog, reads: Mutex<Vec<u64>> }
        impl WindowLog for CountingLog {
            fn scope_id(&self) -> EntityId { self.inner.scope_id() }
            fn head(&self) -> Result<CommittedWindow, StorageError> { self.inner.head() }
            fn all(&self) -> Result<Vec<CommittedWindow>, StorageError> { self.inner.all() }
            fn older(&self, before: u64) -> Result<Option<(CommittedWindow, usize)>, StorageError> {
                let older = self.inner.older(before)?;
                self.reads.lock().extend(older.as_ref().map(|(window, _)| window.generation));
                Ok(older)
            }
            fn append(&self, expected: EntityId, generation: u64, window: &CommittedWindow)
                -> Result<WindowAppend, StorageError> { self.inner.append(expected, generation, window) }
            fn model_generation(&self) -> Result<u64, StorageError> { self.inner.model_generation() }
            fn model_profile(&self) -> Result<Option<(u64, String)>, StorageError> { self.inner.model_profile() }
            fn rebind_model(&self, generation: u64, profile: &str) -> Result<(), StorageError> {
                self.inner.rebind_model(generation, profile)
            }
            fn max_policy_epoch(&self) -> Result<u64, StorageError> { self.inner.max_policy_epoch() }
        }
        let settled = CallStatus::Executed { ok: true };
        let history = MemoryHistory::new();
        let call = |id: &str, status| history.append(ItemKind::ToolCall {
            call_id: id.into(), tool: "native".into(), args_ref: "args".into(), status,
        }, "call", 3);
        let result = |id: &str, status| history.append(ItemKind::ToolResult { call_id: id.into(), status }, "result", 3);
        for index in 0..120 {
            call(&format!("settled-{index}"), settled);
            result(&format!("settled-{index}"), settled);
        }
        let log = Arc::new(CountingLog { inner: MemoryWindowLog::default(), reads: Mutex::new(Vec::new()) });
        let ledger = WindowLedger::new(log.clone());
        let commit = |ledger: &WindowLedger, leaf: u64| {
            let source = ledger.current().unwrap();
            ledger.commit(PreparedWindow {
                base: WindowBase { source_window: source.id, leaf_seq: leaf,
                    model_generation: ledger.model_generation().unwrap(), policy_epoch: 0 },
                policy: PolicyManifest { id: "fixture".into(), version: "1".into(), ..PolicyManifest::default() },
                entries: vec![WindowEntry::Pointer { from: 0, to: leaf, note: "archived".into(), tokens: 1 }],
                carried_calls: vec![], derivatives: vec![], cost: CostReport::default(),
            }, &history).unwrap()
        };
        let observed = |leaf: u64| call_states(&history.call_items(leaf).unwrap());
        let leaf = || history.leaf_seq().unwrap().unwrap();

        // Genesis is an empty complete baseline: the first cut is complete.
        let first = commit(&ledger, leaf());
        assert!(!first.call_states_delta);
        assert_eq!(first.call_states, observed(leaf()));
        let complete_len = encoded_len(&first.call_states).unwrap();

        // A refreshed status, a new call and an unresolved call land; a call
        // after the prepared leaf is not part of what the worker observed.
        history.set_call_status("settled-3", CallStatus::Unknown);
        call("fresh", settled);
        result("fresh", settled);
        call("open", CallStatus::Pending);
        let prepared_leaf = leaf();
        call("after-preparation", settled);
        let second = commit(&ledger, prepared_leaf);
        assert!(second.call_states_delta);
        assert_eq!(second.call_states.keys().map(String::as_str).collect::<Vec<_>>(),
            vec!["fresh", "open", "settled-3"], "only identities whose lists changed are stored");
        assert_eq!(ledger.baseline(&second).unwrap().states(), &observed(prepared_leaf));
        assert_eq!(second.cost.open_calls, open_calls(&observed(prepared_leaf)));

        // Projection over the fold is the projection of the complete body.
        history.set_call_status("settled-7", CallStatus::Unknown);
        let complete = CommittedWindow { call_states: observed(prepared_leaf), call_states_delta: false, ..second.clone() };
        let projected = ledger.project(&second, &history).unwrap();
        assert!(projected.iter().any(|item| matches!(item, Projected::Event(_))), "the changed unit is restored");
        assert_eq!(projected, WindowLedger::default().project(&complete, &history).unwrap());
        history.set_call_status("settled-7", settled);

        // Deltas continue while their bytes stay below one complete baseline,
        // then a complete checkpoint is written.
        let mut chain = encode_body(&second).unwrap().len();
        let mut deltas = vec![second];
        let checkpoint = loop {
            assert!(deltas.len() < 64, "a checkpoint is written within one baseline of delta bytes");
            call(&format!("round-{}", deltas.len()), settled);
            let window = commit(&ledger, leaf());
            assert_eq!(ledger.baseline(&window).unwrap().states(), &observed(leaf()));
            if !window.call_states_delta { break window; }
            chain += encode_body(&window).unwrap().len();
            assert!(chain < complete_len, "a delta never carries the chain past one complete baseline");
            deltas.push(window);
        };
        assert!(deltas.len() > 2, "{} deltas before the checkpoint", deltas.len());
        assert_eq!(checkpoint.call_states, observed(leaf()));

        // A fresh ledger folds later deltas reading back exactly to the
        // checkpoint: one body per step, none older than it.
        for round in 0..2 {
            call(&format!("after-checkpoint-{round}"), settled);
            commit(&ledger, leaf());
        }
        let head = ledger.current().unwrap();
        assert!(head.call_states_delta);
        log.reads.lock().clear();
        let cold = WindowLedger::new(log.clone());
        assert_eq!(cold.baseline(&head).unwrap().states(), &observed(leaf()));
        assert_eq!(log.reads.lock().as_slice(), &[head.generation - 1, checkpoint.generation]);

        // A rebind keeps the cut and its call facts without storing them again.
        ledger.rebind_model(1, "rebound").unwrap();
        let rebound = ledger.current().unwrap();
        assert_eq!((&rebound.entries, rebound.covers_through), (&head.entries, head.covers_through));
        assert_eq!((rebound.model_generation, rebound.call_states.len()), (1, 0));
        assert!(head.is_adopted() && !rebound.is_adopted());
        assert_eq!(WindowLedger::new(log.clone()).baseline(&rebound).unwrap().states(), &observed(leaf()));
        let next = commit(&ledger, leaf());
        assert_eq!(ledger.baseline(&next).unwrap().states(), &observed(leaf()));
        assert_eq!(next.cost.reusable_prefix_tokens, 0, "new binding: nothing reusable");
        assert!(next.is_adopted());
    }

    #[test]
    fn late_window_transitions_preserve_ranges_provenance_and_fail_closed() {
        struct ObservedHistory {
            history: MemoryHistory,
            reads: Mutex<Vec<(u64, u64)>>,
            missing: Option<u64>,
        }
        impl HistorySource for ObservedHistory {
            fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
                self.reads.lock().push((from, to));
                Ok(self.history.read_range(from, to)?.into_iter()
                    .filter(|item| Some(item.at.seq) != self.missing).collect())
            }
            fn read_event(&self, id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
                self.history.read_event(id)
            }
            fn leaf_seq(&self) -> Result<Option<u64>, StorageError> { self.history.leaf_seq() }
            fn call_items(&self, through: u64) -> Result<Vec<HistoryItem>, StorageError> {
                self.history.call_items(through)
            }
        }
        let mut history = ObservedHistory {
            history: MemoryHistory::new(), reads: Mutex::new(Vec::new()), missing: None,
        };
        let settled = CallStatus::Executed { ok: true };
        // A long retained prefix with many already completed calls exercises
        // baseline comparison without making that prefix a restoration read.
        for index in 0..512 {
            let call_id = format!("historical-{index}");
            history.history.append(ItemKind::User, "earlier request", 5);
            history.history.append(ItemKind::ToolCall {
                call_id: call_id.clone(), tool: "native".into(), args_ref: "earlier-args".into(),
                status: settled,
            }, "earlier call", 7);
            history.history.append(ItemKind::ToolResult { call_id, status: settled }, "earlier result", 11);
            history.history.append(ItemKind::Assistant { cancelled: false }, "earlier response", 13);
        }
        for _ in 2048..4096 { history.history.append(ItemKind::User, "retained ordinary event", 17); }
        history.history.append(ItemKind::ToolCall {
            call_id: "late-a".into(), tool: "native".into(), args_ref: "late-args-a".into(), status: settled,
        }, "late call a", 19);
        history.history.append(ItemKind::User, "interleaved request", 23);
        history.history.append(ItemKind::ToolCall {
            call_id: "late-b".into(), tool: "native".into(), args_ref: "late-args-b".into(), status: settled,
        }, "late call b", 29);
        history.history.append(ItemKind::ToolResult { call_id: "late-a".into(), status: settled }, "late result a", 31);
        history.history.append(ItemKind::Assistant { cancelled: true }, "cancelled attempt", 37);
        history.history.append(ItemKind::ToolResult { call_id: "late-b".into(), status: settled }, "late result b", 41);
        history.history.append(ItemKind::User, "covered suffix", 43);
        history.history.append(ItemKind::Assistant { cancelled: false }, "covered answer", 47);
        let mut window = CommittedWindow::genesis();
        window.covers_through = Some(4103);
        window.call_states = call_states(&history.history.snapshot());
        window.derivatives = vec![Derivative::new("image/png", b"retained-frame".to_vec())];
        window.entries = vec![
            WindowEntry::Pointer { from: 0, to: 4095, note: "retained prefix".into(), tokens: 3 },
            WindowEntry::Note { revision: 7, source: NoteSource::Tool, text: "working observation".into(), tokens: 5 },
            WindowEntry::Text { from: 4096, to: 4098, text: "late summary".into(), tokens: 7 },
            WindowEntry::Image { from: 4098, to: 4101, derivative: 0, tokens: 11 },
            WindowEntry::Pointer { from: 4102, to: 4103, note: "covered suffix".into(), tokens: 13 },
        ];
        history.history.append(ItemKind::User, "uncovered tail", 53);
        history.history.append(ItemKind::Other { event_type: "future@v2".into(), role: "system".into() },
            "opaque original payload", 59);
        let original_window = window.clone();
        // A complete hand-built window is its own baseline; no chain is read.
        let ledger = WindowLedger::default();
        let original = ledger.project(&window, &history).unwrap();
        assert_eq!(history.reads.lock().as_slice(), &[(4104, 4105)]);
        assert!(matches!(&original[3], Projected::Frame { from: 4098, to: 4101, bytes, .. }
            if bytes.as_ref() == b"retained-frame"));
        for (a, b) in [
            (CallStatus::Unknown, settled),
            (settled, CallStatus::Pending),
            (CallStatus::Cancelled, CallStatus::Executed { ok: false }),
        ] {
            history.history.set_call_status("late-a", a);
            history.history.set_call_status("late-b", b);
            history.reads.lock().clear();
            let projected = ledger.project(&window, &history).unwrap();
            let mut expected = original[..2].to_vec();
            expected.extend(history.history.read_range(4096, 4101).unwrap().into_iter().map(Projected::Event));
            expected.extend_from_slice(&original[4..]);
            assert_eq!(projected, expected, "raw identities, roles, statuses, text and tokens stay original");
            assert_eq!(history.reads.lock().as_slice(), &[(4104, 4105), (4096, 4101)]);
        }
        history.missing = Some(4097);
        let error = ledger.project(&window, &history).unwrap_err();
        assert!(error.0.contains("raw range 4096..=4101 is incomplete"));
        history.missing = None;
        history.history.set_call_status("late-a", settled);
        history.history.set_call_status("late-b", settled);
        assert_eq!(ledger.project(&window, &history).unwrap(), original);
        assert_eq!(window, original_window, "projection never rewrites committed provenance");
        // A newly appended result for a retained call changes its ordered
        // metadata even when execution status is unchanged. Its complete unit
        // now crosses the covered suffix and the uncovered raw boundary.
        history.history.append(ItemKind::ToolResult {
            call_id: "late-a".into(), status: settled,
        }, "additional original result", 61);
        history.reads.lock().clear();
        let mut extended = original[..2].to_vec();
        extended.extend(history.history.read_range(4096, 4106).unwrap().into_iter().map(Projected::Event));
        assert_eq!(ledger.project(&window, &history).unwrap(), extended);
        assert_eq!(history.reads.lock().as_slice(), &[(4104, 4106), (4096, 4106)]);
        assert_eq!(window, original_window);
        let mut malformed = window.clone();
        malformed.entries[2] = WindowEntry::Text { from: 4098, to: 4096, text: "invalid".into(), tokens: 1 };
        assert!(ledger.project(&malformed, &history).unwrap_err().0.contains("invalid lossy range"));
    }

    #[test]
    fn changed_execution_status_restores_the_whole_original_unit() {
        let history = MemoryHistory::new();
        let call_id = "call-1";
        history.append(ItemKind::ToolCall {
            call_id: call_id.into(), tool: "native".into(), args_ref: "args".into(),
            status: CallStatus::Executed { ok: true },
        }, "call", 10);
        history.append(ItemKind::User, "interleaved", 10);
        history.append(ItemKind::ToolResult {
            call_id: call_id.into(), status: CallStatus::Executed { ok: true },
        }, "result", 10);
        let ledger = WindowLedger::default();
        let base = WindowBase {
            source_window: ledger.current().unwrap().id, leaf_seq: 2,
            model_generation: 0, policy_epoch: 0,
        };
        let note = "archived completed call".to_string();
        let prepared = PreparedWindow {
            base,
            policy: PolicyManifest {
                id: "fixture".into(),
                version: "1".into(),
                contract: crate::CONTRACT_VERSION,
                requires: vec![],
                ..PolicyManifest::default()
            },
            entries: vec![WindowEntry::Pointer { from: 0, to: 2, tokens: estimate_tokens(&note), note }],
            carried_calls: vec![], derivatives: vec![], cost: CostReport::default(),
        };
        let window = ledger.commit(prepared, &history).unwrap();
        assert!(ledger.project(&window, &history).unwrap().iter().all(|item| matches!(item, Projected::Note { .. })));
        history.set_call_status(call_id, CallStatus::Unknown);
        let projected = ledger.project(&window, &history).unwrap();
        assert_eq!(projected.len(), 3);
        assert!(projected.iter().all(|item| matches!(item, Projected::Event(_))));
        assert!(projected.iter().any(|item| matches!(item,
            Projected::Event(event) if matches!(&event.kind, ItemKind::User))));
        history.set_call_status(call_id, CallStatus::Executed { ok: true });
        assert!(ledger.project(&window, &history).unwrap().iter().all(|item| matches!(item, Projected::Note { .. })));
    }

    #[test]
    fn a_window_carries_one_notebook_revision_or_none() {
        let history = MemoryHistory::new();
        history.append(ItemKind::User, "hello", 10);
        let ledger = WindowLedger::default();
        let base = WindowBase {
            source_window: ledger.current().unwrap().id, leaf_seq: 0,
            model_generation: 0, policy_epoch: 0,
        };
        let policy = PolicyManifest {
            id: "fixture".into(),
            version: "1".into(),
            contract: crate::CONTRACT_VERSION,
            requires: vec![],
            ..PolicyManifest::default()
        };
        let note = |revision: u64, source: NoteSource, text: &str| WindowEntry::Note {
            revision, source, text: text.into(), tokens: estimate_tokens(text),
        };
        let commit = |entries: Vec<WindowEntry>| {
            ledger.commit(PreparedWindow {
                base: base.clone(), policy: policy.clone(), entries,
                carried_calls: vec![], derivatives: vec![], cost: CostReport::default(),
            }, &history)
        };

        // Two revisions in one input is a merge, not a window of this branch.
        let mixed = commit(vec![
            note(1, NoteSource::Tool, "first"),
            note(2, NoteSource::Tool, "second"),
        ]);
        assert!(matches!(&mixed, Err(CommitError::Storage(error))
            if error.to_string().contains("one input shows one revision")));
        // A clearing revision is the absence of a note, not a note.
        let cleared = commit(vec![note(3, NoteSource::Reset, "")]);
        assert!(matches!(&cleared, Err(CommitError::Storage(error))
            if error.to_string().contains("clearing revision is not a window note")));
        // An empty replacement is what `clear` already journals.
        let empty = commit(vec![note(4, NoteSource::Tool, "  ")]);
        assert!(matches!(&empty, Err(CommitError::Storage(error))
            if error.to_string().contains("is empty; clear the notebook instead")));
        // The same revision is admitted and names no raw coverage.
        let window = commit(vec![note(1, NoteSource::Tool, "first")]).unwrap();
        assert_eq!(window.cost.raw_events_covered, 0);
    }

    #[test]
    fn restoring_raw_events_keeps_the_notebook_once() {
        let history = MemoryHistory::new();
        let call_id = "notebook-call";
        history.append(ItemKind::ToolCall {
            call_id: call_id.into(), tool: "native".into(), args_ref: "args".into(),
            status: CallStatus::Executed { ok: true },
        }, "call", 10);
        history.append(ItemKind::ToolResult {
            call_id: call_id.into(), status: CallStatus::Executed { ok: true },
        }, "result", 10);
        let ledger = WindowLedger::default();
        let base = WindowBase {
            source_window: ledger.current().unwrap().id, leaf_seq: 1,
            model_generation: 0, policy_epoch: 0,
        };
        let prepared = PreparedWindow {
            base,
            policy: PolicyManifest {
                id: "fixture".into(),
                version: "1".into(),
                contract: crate::CONTRACT_VERSION,
                requires: vec![],
                ..PolicyManifest::default()
            },
            entries: vec![
                WindowEntry::Note {
                    revision: 2, source: NoteSource::Tool,
                    text: "keep the failing case in mind".into(), tokens: 8,
                },
                WindowEntry::Pointer { from: 0, to: 1, note: "stand-in".into(), tokens: 2 },
            ],
            carried_calls: vec![], derivatives: vec![], cost: CostReport::default(),
        };
        let window = ledger.commit(prepared, &history).unwrap();
        let notes = |projected: &[Projected]| -> Vec<(u64, String)> {
            projected.iter().filter_map(|item| match item {
                Projected::WorkingNote { revision, text, .. } => Some((*revision, text.clone())),
                _ => None,
            }).collect()
        };
        assert_eq!(notes(&ledger.project(&window, &history).unwrap()), vec![(2, "keep the failing case in mind".into())]);
        // The covered call changed, so its raw unit is restored — the note is
        // working state about the branch and must survive that restoration.
        history.set_call_status(call_id, CallStatus::Unknown);
        let restored = ledger.project(&window, &history).unwrap();
        assert_eq!(notes(&restored), vec![(2, "keep the failing case in mind".into())]);
        let seqs: Vec<u64> = restored.iter().filter_map(|item| match item {
            Projected::Event(event) => Some(event.at.seq),
            _ => None,
        }).collect();
        assert_eq!(seqs, vec![0, 1], "the changed unit is restored by its raw range");
    }

    #[test]
    fn overlapping_pointer_and_frame_restore_in_source_order() {
        let history = MemoryHistory::new();
        let call_id = "frame-call";
        history.append(ItemKind::ToolCall {
            call_id: call_id.into(), tool: "native".into(), args_ref: "args".into(),
            status: CallStatus::Executed { ok: true },
        }, "call", 10);
        history.append(ItemKind::User, "interleaved", 10);
        history.append(ItemKind::ToolResult {
            call_id: call_id.into(), status: CallStatus::Executed { ok: true },
        }, "result", 10);
        let ledger = WindowLedger::default();
        let base = WindowBase {
            source_window: ledger.current().unwrap().id, leaf_seq: 2,
            model_generation: 0, policy_epoch: 0,
        };
        let prepared = PreparedWindow {
            base,
            policy: PolicyManifest {
                id: "fixture".into(),
                version: "1".into(),
                contract: crate::CONTRACT_VERSION,
                requires: vec![],
                ..PolicyManifest::default()
            },
            entries: vec![
                WindowEntry::Pointer { from: 0, to: 2, note: "pointer".into(), tokens: 1 },
                WindowEntry::Image { from: 0, to: 2, derivative: 0, tokens: 1 },
            ],
            carried_calls: vec![], derivatives: vec![Derivative::new("image/png", b"frame".to_vec())],
            cost: CostReport::default(),
        };
        let window = ledger.commit(prepared, &history).unwrap();
        history.set_call_status(call_id, CallStatus::Unknown);
        let projected = ledger.project(&window, &history).unwrap();
        let seqs = projected.iter().map(|item| match item {
            Projected::Event(event) => event.at.seq,
            _ => panic!("overlapping lossy group was not restored"),
        }).collect::<Vec<_>>();
        assert_eq!(seqs, vec![0, 1, 2]);
        assert_eq!(window.entries.len(), 2, "committed window itself remains immutable");
    }
}
