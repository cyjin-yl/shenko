//! Provider streaming, public-text gating and bounded durable batches.
//!
//! Real streaming starts at the provider's own stream. This module parses the
//! provider wire, keeps the public content separate from internal control and
//! reasoning, and publishes ordered bounded batches.
//!
//! Two rules shape the projection:
//!
//! * Control syntax is gated incrementally. The subject's control actions are
//!   lines at column zero; a line that could become one is withheld until it
//!   is complete and only then classified. A partial control line and raw
//!   reasoning never reach the public stream or the durable journal.
//! * The terminal receipt is independent of the caller. A subject that
//!   disappears, is cancelled or never reads its channel does not change
//!   whether the terminal evidence is recorded.
//!
//! Batches are bounded by 100 ms or 4 KiB of serialized payload, which is the
//! same bound the durable journal enforces on one unit.

use std::sync::Arc;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use shenko_types::ids::EntityId;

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

/// 主体 Inspect 单独订阅 provider 的原生思考。公共正文和通用 journal 都没有这条数据。
pub trait InspectReasoningSink: Send + Sync {
    fn append_reasoning(
        &self, request_id: EntityId, identity: &StreamIdentity, chunk_seq: u64, text: &str,
    ) -> Result<(), StreamSinkError>;
}

/// The public surface a reader consumes.
pub trait PublicStreamSink: Send + Sync {
    fn inspect_reasoning_sink(&self) -> Option<&dyn InspectReasoningSink> { None }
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
/// A control action is a line at column zero. A line that starts with `[` (or
/// with the `dispatch:` prefix) is withheld until the line is complete, then
/// classified with the same rule the subject's parser uses. Prose is
/// published as it arrives; a control line is dropped from the public stream
/// and remains in the original provider evidence for the subject to parse.
pub struct ControlGate {
    pending: String,
    in_fence: bool,
}

impl Default for ControlGate {
    fn default() -> Self {
        Self { pending: String::new(), in_fence: false }
    }
}

impl ControlGate {
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed a text delta and receive the publishable pieces.
    pub fn push(&mut self, delta: &str) -> Vec<String> {
        self.pending.push_str(delta);
        let mut published = Vec::new();
        while let Some(index) = self.pending.find('\n') {
            // The drained line keeps its own newline; it is the line break
            // that ended it.
            let line: String = self.pending.drain(..=index).collect();
            if let Some(text) = self.classify_line(&line) {
                published.push(text);
            }
        }
        if !self.pending.is_empty() && !self.may_be_control(&self.pending) {
            published.push(std::mem::take(&mut self.pending));
        }
        published
    }

    /// The remaining incomplete line at the end of a stream.
    pub fn finish(&mut self) -> Vec<String> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let line = std::mem::take(&mut self.pending);
        match self.classify_line(&line) {
            Some(text) => vec![text],
            None => Vec::new(),
        }
    }

    /// Whether the incomplete line could still become a control line.
    fn may_be_control(&self, pending: &str) -> bool {
        if self.in_fence {
            return false;
        }
        pending.starts_with('[') || "dispatch:".starts_with(pending)
    }

    /// Classify one complete line. `None` means the line is a control action
    /// and must not be published.
    fn classify_line(&mut self, line: &str) -> Option<String> {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if self.in_fence {
            // Inside a fenced block every line is literal prose.
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                self.in_fence = false;
            }
            return Some(line.to_string());
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            self.in_fence = true;
            return Some(line.to_string());
        }
        // `[reply:kind:id] body` contributes `body` to committed `result.text`
        // (`shenko-subject/src/output.rs`), so stream its public body here too
        // while keeping the control prefix hidden.
        if let Some(after_reply) = trimmed.strip_prefix("[reply:")
            && let Some((target, rest)) = after_reply.split_once(']')
            && target.contains(':')
        {
            let value = rest.strip_prefix(' ').unwrap_or(rest);
            return if value.is_empty() {
                None
            } else {
                Some(format!("{value}{}", &line[trimmed.len()..]))
            };
        }
        if is_control_line(trimmed) {
            return None;
        }
        Some(line.to_string())
    }
}

/// Whether a complete line is a control action under the subject's output
/// contract: column zero, not indented, and either a bracketed tag with an
/// ASCII alphanumeric header or the `dispatch:` prefix. A markdown reference
/// link is prose.
pub fn is_control_line(line: &str) -> bool {
    if line.starts_with([' ', '\t']) {
        return false;
    }
    if line.starts_with("dispatch:") {
        return true;
    }
    let tag = line.strip_prefix('[').and_then(|value| value.split_once(']').map(|(header, _)| header));
    let markdown_reference = line
        .split_once(']')
        .is_some_and(|(_, suffix)| suffix.starts_with(['(', '[', ':']));
    if markdown_reference {
        return false;
    }
    match tag {
        Some(header) => header
            .bytes()
            .next()
            .is_some_and(|byte| byte.is_ascii_alphabetic())
            && header.bytes().all(|byte| byte.is_ascii_alphanumeric() || b":_-.".contains(&byte)),
        None => line
            .strip_prefix('[')
            .is_some_and(|value| value.bytes().next().is_some_and(|byte| byte.is_ascii_lowercase())),
    }
}

/// The state of one publisher.
struct PublisherState {
    sequence: u64,
    chunk_seq: u64,
    pending: Vec<StreamEvent>,
    pending_bytes: usize,
    reasoning: String,
    reasoning_seq: u64,
    reasoning_flushed_at: i64,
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
                reasoning_flushed_at: 0,
                public_text: String::new(),
                first_at_ms: 0,
                last_at_ms: 0,
                gate: ControlGate::new(),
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
        if let Some(inspect) = self.public.as_ref().and_then(|sink| sink.inspect_reasoning_sink()) {
            if let StreamEvent::ReasoningDelta { text } = &event {
                state.reasoning.push_str(text);
            }
            if state.reasoning_seq == 0 || !matches!(event, StreamEvent::ReasoningDelta { .. })
                || state.reasoning.len() >= STREAM_MAX_BATCH_BYTES
                || now_ms.saturating_sub(state.reasoning_flushed_at) >= STREAM_FLUSH_INTERVAL_MS as i64
            {
                self.flush_reasoning(inspect, &mut state, now_ms)?;
            }
        }
        if let StreamEvent::TextDelta { text } = &event {
            if self.identity.literal_content {
                // The web reads the provider's own visible body: each delta
                // leaves as it arrives, in order, without the control gate.
                if !text.is_empty() {
                    let chunk = PublicTextChunk {
                        web_content: Some(self.identity.direct_content),
                        request_id: self.request_id,
                        message_id: self.identity.message_id.clone(),
                        part_id: self.identity.part_id.clone(),
                        stream_id: self.identity.stream_id,
                        attempt_id: self.identity.attempt_id,
                        chunk_seq: state.chunk_seq,
                        text: text.clone(),
                    };
                    state.chunk_seq += 1;
                    if let Some(public) = &self.public {
                        public.publish_text(&chunk)?;
                    }
                }
            } else {
                // Gated content stays invisible until the gate releases it;
                // every released piece becomes visible with its batch.
                for piece in state.gate.push(text) {
                    state.public_text.push_str(&piece);
                }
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

    fn flush_reasoning(&self, sink: &dyn InspectReasoningSink, state: &mut PublisherState, now_ms: i64)
        -> Result<(), StreamSinkError>
    {
        if !state.reasoning.is_empty() {
            sink.append_reasoning(self.request_id, &self.identity, state.reasoning_seq, &state.reasoning)?;
            state.reasoning.clear();
            state.reasoning_seq += 1;
            state.reasoning_flushed_at = now_ms;
        }
        Ok(())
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
                web_content: None,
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
        if let (Some(public), Some(chunk)) = (&self.public, &public_chunk) {
            public.publish_text(chunk)?;
        }
        if let Some(journal) = &self.journal {
            for batch in &batches {
                journal.append_batch(self.request_id, batch)?;
            }
        }
        Ok(())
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
        let inspect_flush = self.public.as_ref().and_then(|sink| sink.inspect_reasoning_sink())
            .map(|sink| self.flush_reasoning(sink, &mut state, now_ms)).transpose();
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
        Ok(())
    }
}
