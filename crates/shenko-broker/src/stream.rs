//! Provider streaming, public-text gating and bounded durable batches.
//!
//! Real streaming starts at the provider's own stream. This module parses the
//! provider wire, keeps the public content separate from internal control and
//! reasoning, and publishes ordered bounded batches.
//!
//! Two rules shape the projection:
//!
//! * Control syntax is gated incrementally. The gate retains the complete
//!   source and withholds a partial line that could still become control
//!   syntax. Once a candidate line is complete, the shared `OutputSource`
//!   classifies the whole line outside Markdown literal ranges. A partial
//!   control line and raw reasoning never reach the public stream or the
//!   durable journal.
//! * The terminal receipt is independent of the caller. A subject that
//!   disappears, is cancelled or never reads its channel does not change
//!   whether the terminal evidence is recorded.
//!
//! Batches are bounded by 100 ms or 4 KiB of serialized payload, which is the
//! same bound the durable journal enforces on one unit.

use std::sync::Arc;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use shenko_types::{
    ids::EntityId,
    output::{
        OutputSource, TURN_END, control_line_content, leading_inline_turn_end_body_offset,
        strip_native_turn_end_from,
    },
};

use crate::request::{InferenceResponse, ProviderBinding, TerminationEvidence, TokenUsage};

/// What a streamed call produced.
#[derive(Debug, Clone, PartialEq)]
pub struct StreamOutcome {
    /// The assembled response of the stream.
    pub response: InferenceResponse,
    /// Provider events observed on the wire.
    pub events: u64,
    /// Batches handed to the durable journal.
    pub batches: u64,
}

/// Flush a pending batch after this many milliseconds.
pub const STREAM_FLUSH_INTERVAL_MS: u64 = 100;
/// Maximum serialized size of one published batch.
pub const STREAM_MAX_BATCH_BYTES: usize = 4096;

/// Whether an event may ever be shown to a reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamVisibility {
    /// Candidate public content. It still passes the control gate.
    Public,
    /// Internal control, reasoning or metadata. It is never published.
    Internal,
}

/// One event of a provider stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum StreamEvent {
    /// A chunk of model text.
    TextDelta { text: String },
    /// A tool call started.
    ToolUseStart { index: u32, id: String, name: String },
    /// A chunk of a tool call's arguments.
    ToolUseDelta { index: u32, partial_json: String },
    /// A tool call ended.
    ToolUseStop { index: u32 },
    /// Provider-native reasoning, available to the explicit Inspect observer only.
    ReasoningDelta { text: String },
    /// Token counters the provider reported.
    Usage { usage: TokenUsage },
    /// The provider's stop reason.
    MessageStop { stop_reason: String },
    /// A provider-side notice that does not change the outcome.
    Warning { code: String, detail: Option<String> },
}

impl StreamEvent {
    pub fn visibility(&self) -> StreamVisibility {
        match self {
            Self::TextDelta { .. } => StreamVisibility::Public,
            Self::ToolUseStart { .. }
            | Self::ToolUseDelta { .. }
            | Self::ToolUseStop { .. }
            | Self::ReasoningDelta { .. }
            | Self::Usage { .. }
            | Self::MessageStop { .. }
            | Self::Warning { .. } => StreamVisibility::Internal,
        }
    }

    /// Whether this event may be written to the durable journal. Reasoning is
    /// excluded: the journal keeps the public projection and the terminal
    /// evidence, not raw chain of thought.
    pub fn journalable(&self) -> bool {
        !matches!(self, Self::ReasoningDelta { .. })
    }
}

/// One ordered batch of stream events.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamBatch {
    pub sequence: u64,
    pub request_id: EntityId,
    pub events: Vec<StreamEvent>,
    /// Serialized size of this batch, bounded by [`STREAM_MAX_BATCH_BYTES`].
    pub bytes: usize,
    pub first_at_ms: i64,
    pub last_at_ms: i64,
}

/// One public text chunk for the reader surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicTextChunk {
    #[serde(default)]
    pub web_content: Option<bool>,
    pub request_id: EntityId,
    /// The message identity allocated when the request was armed.
    pub message_id: String,
    /// The part identity inside that message.
    pub part_id: String,
    /// The durable stream the chunk belongs to. the envelope
    /// carries a stable stream identity through streaming, completion,
    /// failure, cancellation and reconnect.
    pub stream_id: EntityId,
    /// The attempt that owns the request. A new attempt is a new revision,
    /// never a rewrite of the previous one.
    pub attempt_id: EntityId,
    /// Contiguous chunk number starting at zero.
    pub chunk_seq: u64,
    pub text: String,
}

/// Why a stream write failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamSinkError {
    #[error("stream journal write failed: {0}")]
    Journal(String),
    #[error("public stream publish failed: {0}")]
    Publish(String),
}

/// The durable journal of a provider stream.
///
/// The journal is opened when the request is armed, receives ordered batches
/// and a terminal unit, and is closed afterwards. A terminal unit exists even
/// when no batch was ever published.
pub trait StreamJournalSink: Send + Sync {
    fn open_stream(&self, request_id: EntityId, binding: &ProviderBinding) -> Result<(), StreamSinkError>;
    fn append_batch(&self, request_id: EntityId, batch: &StreamBatch) -> Result<(), StreamSinkError>;
    fn append_terminal(
        &self,
        request_id: EntityId,
        terminal: &TerminationEvidence,
    ) -> Result<(), StreamSinkError>;
    fn close_stream(&self, request_id: EntityId) -> Result<(), StreamSinkError>;
}

/// 主体 Inspect 单独订阅 provider 的原生思考和正在写的工具调用。公共正文没有这两条数据。
pub trait InspectStreamSink: Send + Sync {
    fn append_reasoning(
        &self, request_id: EntityId, identity: &StreamIdentity, chunk_seq: u64, text: &str,
    ) -> Result<(), StreamSinkError>;

    /// The tool calls the model is writing, in the order the provider sent
    /// them. Only `ToolUse*` events arrive here. They are a view of the request
    /// in flight: the journal already keeps them, so nothing is stored again.
    fn show_tool_calls(&self, request_id: EntityId, identity: &StreamIdentity, events: Vec<StreamEvent>);
}

/// The public surface a reader consumes.
pub trait PublicStreamSink: Send + Sync {
    fn inspect_stream_sink(&self) -> Option<&dyn InspectStreamSink> { None }
    fn publish_text(&self, chunk: &PublicTextChunk) -> Result<(), StreamSinkError>;
    fn publish_terminal(
        &self,
        request_id: EntityId,
        terminal: &TerminationEvidence,
    ) -> Result<(), StreamSinkError>;
}

/// The identity a streamed request publishes under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamIdentity {
    /// 本轮 S0 采用原生工具，可见正文直接交付给读者。
    pub literal_content: bool,
    pub direct_content: bool,
    /// The message identity allocated when the request was armed.
    pub message_id: String,
    /// The part identity inside that message.
    pub part_id: String,
    /// The durable stream the part belongs to.
    pub stream_id: EntityId,
    /// The attempt that owns the request.
    pub attempt_id: EntityId,
}

impl Default for StreamIdentity {
    fn default() -> Self {
        Self {
            literal_content: false,
            direct_content: false,
            message_id: String::new(),
            part_id: "text/0".into(),
            stream_id: EntityId::nil(),
            attempt_id: EntityId::nil(),
        }
    }
}

/// The incremental gate that keeps control syntax out of the public stream.
///
/// The gate retains the complete source and absolute byte offsets. A partial
/// line that could still become control syntax is withheld; once a candidate
/// line is complete, the shared `OutputSource` classifies the whole line
/// against the source received so far, including Markdown literal ranges.
/// Prose that cannot become a control line still streams incrementally.
///
/// A later reference definition can reclassify an earlier line in the complete
/// decoder. The streaming gate cannot retract text it already projected, so it
/// favors the control interpretation of an ambiguous prefix (suppressing the
/// marker or projecting only a reply body); committed text remains the
/// complete decoder's projection.
pub struct ControlGate {
    /// Everything is the provider's own visible body except the line that
    /// ends the turn. The committed text never carries that line.
    only_turn_end: bool,
    has_visible_content: bool,
    /// In `only_turn_end` mode, once a candidate top-level `[end]` marker
    /// appears (standalone or leading inline `[end]  `/`[end]\t`), defer
    /// emitting the suffix until EOF so a later Markdown reference link
    /// definition (`[end]: /url`) can reclassify it identically to the
    /// complete decoder without retracting already-published chunks.
    defer_until_eof: bool,
    source: String,
    line_start: usize,
    published: usize,
}

impl Default for ControlGate {
    fn default() -> Self {
        Self {
            only_turn_end: false,
            has_visible_content: false,
            defer_until_eof: false,
            source: String::new(),
            line_start: 0,
            published: 0,
        }
    }
}

impl ControlGate {
    pub fn new() -> Self {
        Self::default()
    }

    fn turn_end_only() -> Self {
        Self { only_turn_end: true, ..Self::default() }
    }

    /// Whether the unfinished line may still turn out to be hidden.
    fn holds(&self, pending: &str) -> bool {
        if self.only_turn_end {
            control_line_content(pending).is_some_and(|content| TURN_END.starts_with(content.trim_end()))
        } else {
            may_be_control(pending)
        }
    }

    /// Feed a text delta and receive the publishable pieces.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.source.push_str(delta);
        if self.defer_until_eof {
            return Vec::new();
        }
        let mut published = Vec::new();

        while let Some(index) = self.source[self.line_start..].find('\n') {
            let end = self.line_start + index + 1;
            if let Some(text) = self.classify_line(self.line_start, end)
                && !text.is_empty()
            {
                published.push(text);
            }
            if self.defer_until_eof {
                return published;
            }
            self.line_start = end;
            self.published = end;
        }

        let pending = &self.source[self.line_start..];
        if !pending.is_empty() && !self.holds(pending) {
            if self.only_turn_end
                && !self.has_visible_content
                && self.published == self.line_start
                && leading_inline_turn_end_body_offset(pending).is_some()
                && OutputSource::new(&self.source).is_control_line(self.line_start, pending)
            {
                // Cannot strip yet: a subsequent `[end]: /url` reference
                // definition in a later chunk would reclassify `[end]` as a
                // literal Markdown link. Hold from this line start until EOF.
                self.defer_until_eof = true;
                return published;
            }
            let chunk = self.source[self.published..].to_owned();
            if !chunk.trim().is_empty() {
                self.has_visible_content = true;
            }
            if !chunk.is_empty() {
                published.push(chunk);
            }
            self.published = self.source.len();
        }

        published
    }

    /// The remaining incomplete line at the end of a stream.
    pub fn finish(&mut self) -> Vec<String> {
        if self.defer_until_eof {
            let tail = strip_native_turn_end_from(
                &self.source,
                self.published,
                self.has_visible_content,
            );
            self.line_start = self.source.len();
            self.published = self.source.len();
            self.defer_until_eof = false;
            return if tail.is_empty() {
                Vec::new()
            } else {
                vec![tail]
            };
        }
        if self.line_start == self.source.len() {
            return Vec::new();
        }

        let start = self.line_start;
        let end = self.source.len();
        let published = self
            .classify_line(start, end)
            .filter(|text| !text.is_empty());
        if self.defer_until_eof {
            let tail = strip_native_turn_end_from(
                &self.source,
                self.published,
                self.has_visible_content,
            );
            self.line_start = self.source.len();
            self.published = self.source.len();
            self.defer_until_eof = false;
            return if tail.is_empty() {
                Vec::new()
            } else {
                vec![tail]
            };
        }
        self.line_start = end;
        self.published = end;
        published.into_iter().collect()
    }

    /// Classify one complete line. `None` means the line is a control action
    /// and must not be published.
    fn classify_line(&mut self, start: usize, end: usize) -> Option<String> {
        let line = &self.source[start..end];
        let trimmed = line.trim_end_matches(['\r', '\n']);
        let has_non_ws = !trimmed.trim().is_empty();
        let Some(content) = control_line_content(trimmed) else {
            if has_non_ws {
                self.has_visible_content = true;
            }
            return Some(self.source[self.published..end].to_owned());
        };

        if self.only_turn_end {
            if self.published == start {
                let is_standalone = content.trim_end() == TURN_END;
                let is_leading_inline = !self.has_visible_content
                    && leading_inline_turn_end_body_offset(trimmed).is_some();
                if (is_standalone || is_leading_inline)
                    && OutputSource::new(&self.source).is_control_line(start, trimmed)
                {
                    // Defer from `start` until EOF so any later `[end]: /url`
                    // reference definition keeps streaming 100% consistent with
                    // the complete decoder.
                    self.defer_until_eof = true;
                    return None;
                }
            }
            if has_non_ws {
                self.has_visible_content = true;
            }
            return Some(self.source[self.published..end].to_owned());
        }

        // Keep the gate's cheap candidate rule, but leave the final control /
        // literal decision to the same classifier used by complete decoders.
        // Markdown is parsed only when a candidate line is actually complete.
        if !content.starts_with('[') && !content.starts_with("dispatch:") {
            if has_non_ws {
                self.has_visible_content = true;
            }
            return Some(self.source[self.published..end].to_owned());
        }

        let source = OutputSource::new(&self.source);
        if !source.is_control_line(start, trimmed) {
            if has_non_ws {
                self.has_visible_content = true;
            }
            return Some(self.source[self.published..end].to_owned());
        }

        // `[reply:kind:id] body` contributes `body` to committed `result.text`
        // (`shenko-subject/src/output.rs`), so stream its public body here too
        // while keeping the control prefix hidden.
        if let Some(after_reply) = content.strip_prefix("[reply:")
            && let Some((target, rest)) = after_reply.split_once(']')
            && target.contains(':')
        {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            return if value.is_empty() {
                None
            } else {
                let out = format!("{value}{}", &line[trimmed.len()..]);
                if !value.trim().is_empty() {
                    self.has_visible_content = true;
                }
                Some(out)
            };
        }

        None
    }
}

fn may_be_control(pending: &str) -> bool {
    // An indentation-only delta is not yet known to be prose. Four spaces or a
    // tab make the completed line literal, but publishing the indent alone
    // would lose that context before a following `[remember]` (or other
    // control-looking text) arrives in the next delta.
    if pending.bytes().all(|byte| matches!(byte, b' ' | b'\t')) {
        return true;
    }
    let Some(content) = control_line_content(pending) else {
        return false;
    };
    content.is_empty() || content.starts_with('[') || "dispatch:".starts_with(content)
}

/// The state of one publisher.
struct PublisherState {
    sequence: u64,
    chunk_seq: u64,
    pending: Vec<StreamEvent>,
    pending_bytes: usize,
    reasoning: String,
    reasoning_seq: u64,
    reasoning_first_at_ms: i64,
    /// Tool call events not yet shown to Inspect.
    tool_events: Vec<StreamEvent>,
    tools_shown_at: i64,
    /// Visible text released by the gate and not yet published. It leaves as
    /// one chunk per bounded batch, with the journal batch it belongs to.
    public_text: String,
    first_at_ms: i64,
    last_at_ms: i64,
    gate: ControlGate,
    opened: bool,
    terminal_sent: bool,
}

/// Publishes ordered bounded batches to a durable journal and to the public
/// surface.
pub struct BoundedStreamPublisher {
    request_id: EntityId,
    identity: StreamIdentity,
    journal: Option<Arc<dyn StreamJournalSink>>,
    public: Option<Arc<dyn PublicStreamSink>>,
    state: Mutex<PublisherState>,
}

impl BoundedStreamPublisher {
    pub fn new(
        request_id: EntityId,
        identity: StreamIdentity,
        journal: Option<Arc<dyn StreamJournalSink>>,
        public: Option<Arc<dyn PublicStreamSink>>,
    ) -> Self {
        let gate = if identity.literal_content { ControlGate::turn_end_only() } else { ControlGate::new() };
        Self {
            request_id,
            identity,
            journal,
            public,
            state: Mutex::new(PublisherState {
                sequence: 0,
                chunk_seq: 0,
                pending: Vec::new(),
                pending_bytes: 0,
                reasoning: String::new(),
                reasoning_seq: 0,
                reasoning_first_at_ms: 0,
                tool_events: Vec::new(),
                tools_shown_at: 0,
                public_text: String::new(),
                first_at_ms: 0,
                last_at_ms: 0,
                gate,
                opened: false,
                terminal_sent: false,
            }),
        }
    }

    /// Whether a durable journal is installed. Without one, a stream is not
    /// offered: content is never dropped silently.
    pub fn has_journal(&self) -> bool {
        self.journal.is_some()
    }

    /// How many public text chunks were handed to the reader surface.
    pub fn published_chunks(&self) -> u64 {
        self.state.lock().expect("stream publisher state poisoned").chunk_seq
    }

    /// Open the durable stream. It happens once, before the first event.
    pub fn open(&self, binding: &ProviderBinding, now_ms: i64) -> Result<(), StreamSinkError> {
        let mut state = self.state.lock().expect("stream publisher state poisoned");
        if state.opened {
            return Ok(());
        }
        if let Some(journal) = &self.journal {
            journal.open_stream(self.request_id, binding)?;
        }
        state.opened = true;
        state.first_at_ms = now_ms;
        state.last_at_ms = now_ms;
        Ok(())
    }

    /// Push one provider event.
    pub fn push(&self, event: StreamEvent, now_ms: i64) -> Result<(), StreamSinkError> {
        let mut state = self.state.lock().expect("stream publisher state poisoned");
        if state.terminal_sent {
            return Ok(());
        }
        if state.pending.is_empty() {
            state.first_at_ms = now_ms;
        }
        state.last_at_ms = now_ms;
        if let Some(inspect) = self.public.as_ref().and_then(|sink| sink.inspect_stream_sink()) {
            if let StreamEvent::ReasoningDelta { text } = &event {
                // 上一批同步提交的耗时不属于下一批。慢盘上若从上次
                // 提交前计时，之后每个 token 都会立即触发一次提交。
                if state.reasoning.is_empty() { state.reasoning_first_at_ms = now_ms; }
                state.reasoning.push_str(text);
            }
            if state.reasoning_seq == 0 || !matches!(event, StreamEvent::ReasoningDelta { .. })
                || state.reasoning.len() >= STREAM_MAX_BATCH_BYTES
                || now_ms.saturating_sub(state.reasoning_first_at_ms) >= STREAM_FLUSH_INTERVAL_MS as i64
            {
                self.flush_reasoning(inspect, &mut state)?;
            }
            let delta = matches!(event, StreamEvent::ToolUseDelta { .. });
            if delta || matches!(event, StreamEvent::ToolUseStart { .. } | StreamEvent::ToolUseStop { .. }) {
                state.tool_events.push(event.clone());
                if !delta || now_ms.saturating_sub(state.tools_shown_at) >= STREAM_FLUSH_INTERVAL_MS as i64 {
                    self.show_tool_events(inspect, &mut state, now_ms);
                }
            }
        }
        if let StreamEvent::TextDelta { text } = &event {
            // Gated content stays invisible until the gate releases it. Every
            // chunk is one durable commit, so a released piece leaves with its
            // batch and not per token.
            for piece in state.gate.push(text) {
                state.public_text.push_str(&piece);
            }
        }
        if event.journalable() {
            let size = serde_json::to_string(&event).map(|json| json.len()).unwrap_or(0);
            state.pending_bytes += size;
            state.pending.push(event);
        }
        let elapsed = now_ms.saturating_sub(state.first_at_ms);
        if state.pending_bytes >= STREAM_MAX_BATCH_BYTES
            || state.public_text.len() >= STREAM_MAX_BATCH_BYTES
            || elapsed >= STREAM_FLUSH_INTERVAL_MS as i64
        {
            drop(state);
            self.flush(now_ms)?;
        }
        Ok(())
    }

    fn flush_reasoning(&self, sink: &dyn InspectStreamSink, state: &mut PublisherState)
        -> Result<(), StreamSinkError>
    {
        let mut sent = 0;
        while sent < state.reasoning.len() {
            let end = state.reasoning.floor_char_boundary(sent + STREAM_MAX_BATCH_BYTES);
            if let Err(error) = sink.append_reasoning(
                self.request_id, &self.identity, state.reasoning_seq, &state.reasoning[sent..end],
            ) {
                // 终态重试仍使用原序号，只保留未确认的部分。
                state.reasoning.replace_range(..sent, "");
                return Err(error);
            }
            state.reasoning_seq += 1;
            sent = end;
        }
        state.reasoning.clear();
        Ok(())
    }

    fn show_tool_events(&self, sink: &dyn InspectStreamSink, state: &mut PublisherState, now_ms: i64) {
        if !state.tool_events.is_empty() {
            sink.show_tool_calls(self.request_id, &self.identity, std::mem::take(&mut state.tool_events));
            state.tools_shown_at = now_ms;
        }
    }

    /// Publish the pending batch, respecting the serialized size bound.
    pub fn flush(&self, now_ms: i64) -> Result<(), StreamSinkError> {
        self.flush_batch(now_ms, false)
    }

    /// `terminal` also releases the line the gate holds back until it can
    /// tell whether it is a control line: at the terminal nothing can follow
    /// it, so its visible part leaves with the final batch.
    fn flush_batch(&self, now_ms: i64, terminal: bool) -> Result<(), StreamSinkError> {
        let mut state = self.state.lock().expect("stream publisher state poisoned");
        if terminal && !state.terminal_sent {
            for piece in state.gate.finish() {
                state.public_text.push_str(&piece);
            }
        }
        // Every piece the gate released becomes visible with its batch; the
        // chunk numbering stays contiguous for the committed projection.
        let public_chunk = if state.public_text.is_empty() {
            None
        } else {
            let chunk = PublicTextChunk {
                web_content: self.identity.literal_content.then_some(self.identity.direct_content),
                request_id: self.request_id,
                message_id: self.identity.message_id.clone(),
                part_id: self.identity.part_id.clone(),
                stream_id: self.identity.stream_id,
                attempt_id: self.identity.attempt_id,
                chunk_seq: state.chunk_seq,
                text: std::mem::take(&mut state.public_text),
            };
            state.chunk_seq += 1;
            Some(chunk)
        };
        if state.pending.is_empty() {
            drop(state);
            return match (&self.public, &public_chunk) {
                (Some(public), Some(chunk)) => public.publish_text(chunk),
                _ => Ok(()),
            };
        }
        let events = std::mem::take(&mut state.pending);
        state.pending_bytes = 0;
        let first_at = state.first_at_ms;
        let last_at = now_ms.max(state.last_at_ms);
        let mut sequence = state.sequence;
        let mut current: Vec<StreamEvent> = Vec::new();
        let mut batches: Vec<StreamBatch> = Vec::new();
        for event in events {
            for piece in split_event(event) {
                current.push(piece);
                let probe = make_batch(sequence, self.request_id, &current, first_at, last_at);
                let size = serde_json::to_string(&probe).map(|json| json.len()).unwrap_or(usize::MAX);
                if size > STREAM_MAX_BATCH_BYTES && current.len() > 1 {
                    let popped = current.pop().expect("batch checked non-empty");
                    batches.push(make_batch(sequence, self.request_id, &current, first_at, last_at));
                    sequence += 1;
                    current = vec![popped];
                }
            }
        }
        if !current.is_empty() {
            batches.push(make_batch(sequence, self.request_id, &current, first_at, last_at));
            sequence += 1;
        }
        state.sequence = sequence;
        state.first_at_ms = now_ms;
        drop(state);
        let published = match (&self.public, &public_chunk) {
            (Some(public), Some(chunk)) => public.publish_text(chunk),
            _ => Ok(()),
        };
        // The batch has left the buffers: a refused publication must not keep
        // what the provider already said out of the journal.
        if let Some(journal) = &self.journal {
            for batch in &batches {
                journal.append_batch(self.request_id, batch)?;
            }
        }
        published
    }

    /// Publish the terminal evidence. It is independent of the caller: a
    /// dropped receiver does not cancel this write.
    pub fn finish(
        &self,
        terminal: &TerminationEvidence,
        now_ms: i64,
    ) -> Result<(), StreamSinkError> {
        self.flush_batch(now_ms, true)?;
        let mut state = self.state.lock().expect("stream publisher state poisoned");
        if state.terminal_sent {
            return Ok(());
        }
        let inspect_flush = self.public.as_ref().and_then(|sink| sink.inspect_stream_sink())
            .map(|sink| {
                self.show_tool_events(sink, &mut state, now_ms);
                self.flush_reasoning(sink, &mut state)
            }).transpose();
        state.terminal_sent = true;
        drop(state);
        if let Some(journal) = &self.journal {
            journal.append_terminal(self.request_id, terminal)?;
            journal.close_stream(self.request_id)?;
        }
        if let Some(public) = &self.public {
            public.publish_terminal(self.request_id, terminal)?;
        }
        inspect_flush.map(|_| ())
    }
}

/// Build one batch envelope.
fn make_batch(
    sequence: u64,
    request_id: EntityId,
    events: &[StreamEvent],
    first_at_ms: i64,
    last_at_ms: i64,
) -> StreamBatch {
    StreamBatch {
        sequence,
        request_id,
        events: events.to_vec(),
        bytes: 0,
        first_at_ms,
        last_at_ms,
    }
}

/// Split one oversized event into pieces that fit the batch bound. A text
/// delta is split on a character boundary so no UTF-8 sequence is broken.
fn split_event(event: StreamEvent) -> Vec<StreamEvent> {
    let size = serde_json::to_string(&event).map(|json| json.len()).unwrap_or(0);
    if size <= STREAM_MAX_BATCH_BYTES {
        return vec![event];
    }
    match event {
        StreamEvent::TextDelta { text } => {
            let mut pieces = Vec::new();
            let mut rest = text;
            while rest.len() > 1024 {
                let middle = rest.len() / 2;
                let boundary = rest
                    .char_indices()
                    .map(|(index, _)| index)
                    .take_while(|index| *index <= middle)
                    .last()
                    .unwrap_or(0);
                let (head, tail) = rest.split_at(boundary);
                pieces.push(StreamEvent::TextDelta { text: head.to_string() });
                rest = tail.to_string();
            }
            pieces.push(StreamEvent::TextDelta { text: rest });
            pieces
        }
        other => vec![other],
    }
}

/// One decoded server-sent-events frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// The incremental decoder of a `text/event-stream` body.
#[derive(Debug, Default)]
pub struct SseDecoder {
    event: Option<String>,
    data: Vec<String>,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one line. A frame is complete when a blank line arrives. The
    /// callers split the body on `\n` and keep the terminator, so a line may
    /// end in `\n` or `\r\n`; the line ending is stripped before the
    /// boundary test. A separator that kept its `\n` is still blank.
    pub fn feed_line(&mut self, line: &str) -> Option<SseFrame> {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if self.data.is_empty() && self.event.is_none() {
                return None;
            }
            let frame = SseFrame {
                event: self.event.take(),
                data: self.data.join("\n"),
            };
            self.data.clear();
            return Some(frame);
        }
        if let Some(value) = line.strip_prefix("event:") {
            self.event = Some(value.trim().to_string());
            return None;
        }
        if let Some(value) = line.strip_prefix("data:") {
            self.data.push(value.strip_prefix(' ').unwrap_or(value).to_string());
        }
        None
    }

    /// Flush any buffered event/data at clean EOF when a provider closed the
    /// stream without a trailing blank line.
    pub fn finish(&mut self) -> Option<SseFrame> {
        if self.data.is_empty() && self.event.is_none() {
            return None;
        }
        let frame = SseFrame {
            event: self.event.take(),
            data: self.data.join("\n"),
        };
        self.data.clear();
        Some(frame)
    }
}

/// Why a provider stream frame could not be interpreted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StreamParseError {
    #[error("provider stream frame is not valid JSON: {0}")]
    InvalidJson(String),
    #[error("provider stream reported an error: {0}")]
    ProviderError(String),
}

/// Interpret one Anthropic Messages stream frame.
pub fn parse_anthropic_frame(frame: &SseFrame) -> Result<Vec<StreamEvent>, StreamParseError> {
    crate::compat::response::parse_anthropic_messages_frame(frame)
}

/// Interpret one OpenAI-compatible stream frame.
pub fn parse_openai_frame(frame: &SseFrame) -> Result<Vec<StreamEvent>, StreamParseError> {
    crate::compat::response::parse_openai_completions_frame(frame)
}

#[cfg(test)]
mod reply_gate_tests {
    use super::ControlGate;

    fn project(chunks: &[&str]) -> String {
        let mut gate = ControlGate::default();
        let mut out = String::new();
        for piece in chunks {
            for chunk in gate.push(piece) {
                out.push_str(&chunk);
            }
        }
        for chunk in gate.finish() {
            out.push_str(&chunk);
        }
        assert!(gate.finish().is_empty(), "finish must be idempotent");
        out
    }

    #[test]
    fn control_gate_streams_reply_body_and_hides_other_controls() {
        let mut gate = ControlGate::default();
        let mut out = String::new();
        for piece in [
            "思考一下。\n",
            "[reply:private:12345] 你好呀！\n",
            "[dispose] {\"event_id\":\"e1\",\"disposition\":\"acknowledged\"}\n",
            "[reply:group:99]\n",
            "继续正文",
        ] {
            for chunk in gate.push(piece) {
                out.push_str(&chunk);
            }
        }
        for chunk in gate.finish() {
            out.push_str(&chunk);
        }
        assert_eq!(out, "思考一下。\n你好呀！\n继续正文");
    }

    #[test]
    fn control_gate_handles_paragraph_indentation_without_publishing_literals() {
        let mut gate = ControlGate::default();
        let mut out = String::new();
        for piece in [
            "思考一下。\n",
            " ",
            "[remember] hidden\n",
            "  [reply:private:1] 正文\n",
            "    [remember] literal code\n",
            "\t[remember] literal tab\n",
            " ```text\n",
            " [remember] fenced literal\n",
            " ```\n",
        ] {
            for chunk in gate.push(piece) {
                out.push_str(&chunk);
            }
        }
        for chunk in gate.finish() {
            out.push_str(&chunk);
        }
        assert_eq!(out, "思考一下。\n正文\n    [remember] literal code\n\t[remember] literal tab\n ```text\n [remember] fenced literal\n ```\n");
    }

    #[test]
    fn control_gate_keeps_indentation_context_across_deltas() {
        for (indent, text) in [
            ("    ", "[remember] literal code\n"),
            ("\t", "[remember] literal tab\n"),
            ("    ", "[reply:private:10001] literal reply code\n"),
            ("\t", "[reply:private:10001] literal reply tab\n"),
        ] {
            let mut gate = ControlGate::default();
            assert!(gate.push(indent).is_empty(), "indent must wait for its line");

            let mut out = String::new();
            for chunk in gate.push(text) {
                out.push_str(&chunk);
            }
            for chunk in gate.finish() {
                out.push_str(&chunk);
            }
            assert_eq!(out, format!("{indent}{text}"));
        }
    }

    #[test]
    fn control_gate_keeps_quote_and_list_continuations_literal() {
        assert_eq!(
            project(&["> 引言\n", "  [reply:private:10001] 正文\n"]),
            "> 引言\n  [reply:private:10001] 正文\n"
        );
        assert_eq!(
            project(&["- 条目\n", " [remember] 记一笔\n"]),
            "- 条目\n [remember] 记一笔\n"
        );
    }

    #[test]
    fn control_gate_keeps_html_and_fenced_controls_literal() {
        for raw in [
            "<div>\n  [remember] html literal\n</div>\n",
            "```text\n [remember] fenced literal\n```\n",
            "- 条目\n\n  ```text\n  [remember] list fenced literal\n  ```\n",
            "> ```text\n> [remember] quote fenced literal\n> ```\n",
        ] {
            assert_eq!(project(&[raw]), raw, "literal region changed: {raw:?}");
        }
    }

    #[test]
    fn control_gate_still_projects_only_top_level_control_bodies() {
        assert_eq!(
            project(&["[remember] x\n", "dispatch: hidden\n", "[reply:private:10001] 正文\n"]),
            "正文\n"
        );
        assert_eq!(
            project(&["hello ", "[remember] not a control\n"]),
            "hello [remember] not a control\n"
        );
    }

    #[test]
    fn control_gate_cannot_reclassify_text_before_a_later_reference_definition() {
        // The prefix is an apparent reply control, so its body streams. Only a
        // later reference definition reveals the complete decoder's literal
        // reading; the public stream cannot retract the earlier projection.
        assert_eq!(
            project(&["[reply:private:1] evidence\n", "[reply:private:1]: /target\n"]),
            "evidence\n[reply:private:1]: /target\n"
        );
    }

    #[test]
    fn control_gate_turn_end_only_matches_native_visible_text_stripping() {
        let stream_chars = |raw: &str| -> String {
            let mut gate = ControlGate::turn_end_only();
            let mut out = String::new();
            for ch in raw.chars() {
                let mut buf = [0u8; 4];
                let piece = ch.encode_utf8(&mut buf);
                for chunk in gate.push(piece) {
                    out.push_str(&chunk);
                }
            }
            for chunk in gate.finish() {
                out.push_str(&chunk);
            }
            assert!(gate.finish().is_empty());
            out
        };
        for raw in [
            "正文完成。\n\n[end]",
            "正文完成。\r\n  [end]   \r\n",
            "[end]\n正文内容",
            "[end]  正文内容",
            "[end]  正文内容\n\n[end]",
            "  [end]\t制表符正文\n[end]\n",
            "代码里的 [end] 标记不要删",
            "[end] 是用来结束本轮的标记",
            "```text\n[end]\n[end]  示例\n```\n正文\n[end]\n",
            "    [end]\n",
            "> 引用\n[end]\n",
            "[end]  链接\n\n[end]: /spec\n",
            "正文\n[end]\n\n[end]: /spec\n",
        ] {
            let expected = shenko_types::output::strip_native_turn_end(raw);
            assert_eq!(
                stream_chars(raw),
                expected,
                "char-by-char stream must match committed visible text for {raw:?}"
            );
            let mut whole = ControlGate::turn_end_only();
            let mut out = whole.push(raw).concat();
            out.push_str(&whole.finish().concat());
            assert_eq!(
                out, expected,
                "single-chunk stream must match committed visible text for {raw:?}"
            );
        }

        // Exact two-chunk split for Markdown reference definitions arriving after
        // an apparent leading/mid-document `[end]` marker must match complete decode.
        for chunks in [
            vec!["[end]  链接", "\n\n[end]: /spec\n"],
            vec!["[end]  链接\n", "\n[end]: /spec\n"],
            vec!["正文\n", "[end]\n", "\n[end]: /spec\n"],
        ] {
            let raw = chunks.concat();
            let expected = shenko_types::output::strip_native_turn_end(&raw);
            assert_eq!(expected, raw, "reference definition keeps [end] literal: {raw:?}");
            let mut gate = ControlGate::turn_end_only();
            let mut out = String::new();
            for piece in chunks {
                for chunk in gate.push(piece) {
                    out.push_str(&chunk);
                }
            }
            for chunk in gate.finish() {
                out.push_str(&chunk);
            }
            assert_eq!(out, expected, "split-chunk stream must match complete decode: {raw:?}");
        }

        // Ordinary prose without leading `[end]` still streams with zero latency.
        let mut live = ControlGate::turn_end_only();
        assert_eq!(live.push("你好，"), vec!["你好，".to_string()]);
        assert_eq!(live.push("正在处理。"), vec!["正在处理。".to_string()]);
        assert_eq!(live.push("\n[end]"), vec!["\n".to_string()]);
        assert!(live.finish().is_empty());
    }
}

#[cfg(test)]
mod publisher_tests {
    use super::*;

    #[derive(Default)]
    struct Recorded(Mutex<Vec<(u64, String)>>);
    impl PublicStreamSink for Recorded {
        fn publish_text(&self, chunk: &PublicTextChunk) -> Result<(), StreamSinkError> {
            self.0.lock().expect("recorded chunks").push((chunk.chunk_seq, chunk.text.clone()));
            Ok(())
        }
        fn publish_terminal(&self, _: EntityId, _: &TerminationEvidence) -> Result<(), StreamSinkError> {
            Ok(())
        }
    }

    #[test]
    fn visible_text_leaves_per_batch_and_the_held_last_line_at_the_terminal() -> Result<(), StreamSinkError> {
        let sink = Arc::new(Recorded::default());
        let publisher = BoundedStreamPublisher::new(
            EntityId::new(), StreamIdentity::default(), None,
            Some(Arc::clone(&sink) as Arc<dyn PublicStreamSink>));
        let delta = |text: &str| StreamEvent::TextDelta { text: text.into() };
        publisher.push(delta("你好"), 0)?;
        assert!(sink.0.lock().expect("recorded chunks").is_empty(), "a delta inside the batch window waits");
        publisher.push(delta("呀\n"), STREAM_FLUSH_INTERVAL_MS as i64)?;
        publisher.push(delta("[reply:private:1] 再见"), STREAM_FLUSH_INTERVAL_MS as i64 + 10)?;
        publisher.finish(&TerminationEvidence::unknown(), STREAM_FLUSH_INTERVAL_MS as i64 + 20)?;
        assert_eq!(*sink.0.lock().expect("recorded chunks"),
            vec![(0, "你好呀\n".to_string()), (1, "再见".to_string())]);

        // The provider's own body keeps its control-looking lines. Only the
        // line that ends the turn never shows, however it is cut.
        let sink = Arc::new(Recorded::default());
        let publisher = BoundedStreamPublisher::new(
            EntityId::new(), StreamIdentity { literal_content: true, ..StreamIdentity::default() }, None,
            Some(Arc::clone(&sink) as Arc<dyn PublicStreamSink>));
        for at in 0..=STREAM_FLUSH_INTERVAL_MS as i64 { publisher.push(delta("字"), at)?; }
        for piece in ["\n[remember] 原文\n", "[en", "v]\n\n[e", "nd", "]"] {
            publisher.push(delta(piece), STREAM_FLUSH_INTERVAL_MS as i64 + 10)?;
        }
        publisher.finish(&TerminationEvidence::unknown(), STREAM_FLUSH_INTERVAL_MS as i64 + 20)?;
        assert_eq!(*sink.0.lock().expect("recorded chunks"),
            vec![(0, "字".repeat(STREAM_FLUSH_INTERVAL_MS as usize + 1)), (1, "\n[remember] 原文\n[env]\n\n".to_string())]);
        Ok(())
    }

    #[derive(Default)]
    struct Inspect(Mutex<Vec<(u64, String)>>);
    impl PublicStreamSink for Inspect {
        fn inspect_stream_sink(&self) -> Option<&dyn InspectStreamSink> { Some(self) }
        fn publish_text(&self, _: &PublicTextChunk) -> Result<(), StreamSinkError> {
            panic!("Inspect data reached public text")
        }
        fn publish_terminal(&self, _: EntityId, _: &TerminationEvidence) -> Result<(), StreamSinkError> { Ok(()) }
    }
    impl InspectStreamSink for Inspect {
        fn append_reasoning(&self, _: EntityId, _: &StreamIdentity, seq: u64, text: &str) -> Result<(), StreamSinkError> {
            self.0.lock().unwrap().push((seq, text.to_owned()));
            Ok(())
        }
        fn show_tool_calls(&self, _: EntityId, _: &StreamIdentity, _: Vec<StreamEvent>) {}
    }

    #[test]
    fn slow_inspect_writes_do_not_force_one_commit_per_token() -> Result<(), StreamSinkError> {
        let inspect = Arc::new(Inspect::default());
        let journal = Arc::new(Journal::default());
        let publisher = BoundedStreamPublisher::new(
            EntityId::new(), StreamIdentity::default(), Some(journal.clone()), Some(inspect.clone()));
        for token in 0..9 {
            // 每 25ms 一片，每次同步提交把下一片到达时的时钟推迟 1300ms。
            let writes = inspect.0.lock().unwrap().len() as i64;
            publisher.push(StreamEvent::ReasoningDelta { text: token.to_string() }, 25 * token + 1300 * writes)?;
        }
        assert_eq!(*inspect.0.lock().unwrap(), vec![(0, "0".to_owned()), (1, "12345".to_owned())]);
        publisher.finish(&TerminationEvidence::unknown(), 2810)?;
        assert_eq!(*inspect.0.lock().unwrap(), vec![(0, "0".to_owned()), (1, "12345".to_owned()), (2, "678".to_owned())]);
        assert!(journal.0.lock().unwrap().is_empty());
        Ok(())
    }

    #[test]
    fn inspect_splits_oversized_utf8_and_flushes_the_tail_before_switching() -> Result<(), StreamSinkError> {
        let inspect = Arc::new(Inspect::default());
        let publisher = BoundedStreamPublisher::new(
            EntityId::new(), StreamIdentity::default(), None, Some(inspect.clone()));
        let text = "字".repeat(STREAM_MAX_BATCH_BYTES);
        publisher.push(StreamEvent::ReasoningDelta { text: text.clone() }, 0)?;
        publisher.push(StreamEvent::ReasoningDelta { text: "尾".into() }, 1)?;
        publisher.push(StreamEvent::MessageStop { stop_reason: "stop".into() }, 2)?;
        let chunks = inspect.0.lock().unwrap();
        assert!(chunks.iter().enumerate().all(|(i, (seq, part))|
            *seq == i as u64 && !part.is_empty() && part.len() <= STREAM_MAX_BATCH_BYTES));
        assert_eq!(chunks.iter().map(|(_, part)| part.as_str()).collect::<String>(), text + "尾");
        Ok(())
    }

    struct Refusing;
    impl PublicStreamSink for Refusing {
        fn publish_text(&self, _: &PublicTextChunk) -> Result<(), StreamSinkError> {
            Err(StreamSinkError::Publish("refused".into()))
        }
        fn publish_terminal(&self, _: EntityId, _: &TerminationEvidence) -> Result<(), StreamSinkError> { Ok(()) }
    }

    #[derive(Default)]
    struct Journal(Mutex<Vec<StreamEvent>>);
    impl StreamJournalSink for Journal {
        fn open_stream(&self, _: EntityId, _: &ProviderBinding) -> Result<(), StreamSinkError> { Ok(()) }
        fn append_batch(&self, _: EntityId, batch: &StreamBatch) -> Result<(), StreamSinkError> {
            self.0.lock().expect("journal").extend(batch.events.iter().cloned());
            Ok(())
        }
        fn append_terminal(&self, _: EntityId, _: &TerminationEvidence) -> Result<(), StreamSinkError> { Ok(()) }
        fn close_stream(&self, _: EntityId) -> Result<(), StreamSinkError> { Ok(()) }
    }

    #[test]
    fn a_refused_publication_keeps_its_batch_in_the_journal() {
        let journal = Arc::new(Journal::default());
        let publisher = BoundedStreamPublisher::new(
            EntityId::new(), StreamIdentity { literal_content: true, ..StreamIdentity::default() },
            Some(Arc::clone(&journal) as Arc<dyn StreamJournalSink>), Some(Arc::new(Refusing)));
        let delta = |text: &str| StreamEvent::TextDelta { text: text.into() };
        assert!(publisher.push(delta("前"), 0).is_ok());
        assert!(publisher.push(delta("后"), STREAM_FLUSH_INTERVAL_MS as i64).is_err());
        assert!(publisher.finish(&TerminationEvidence::unknown(), STREAM_FLUSH_INTERVAL_MS as i64 + 1).is_ok());
        assert_eq!(*journal.0.lock().expect("journal"), vec![delta("前"), delta("后")]);
    }
}
