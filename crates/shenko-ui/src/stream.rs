//! Durable stream sink — 流数据与显示状态.
//!
//! Real streaming starts at the provider stream (ArchBroker), is gated to
//! public text using the canonical output source boundaries, and lands here.
//! Each chunk is persisted with `Store::append_output_part` BEFORE it is broadcast
//! to browsers, so "durable" always precedes "visible" and a reconnect resumes
//! from a durable cursor instead of a guessed snapshot.
//!
//! Producer boundary: whoever owns the provider stream (bin/shenko wiring once
//! ArchBroker lands `InferenceStreamEvent`) calls [`StreamSink::publish`]. The
//! publish path stays non-blocking (bounded channel try_send) so a slow or
//! absent consumer never backpressures the subject.
//!
//! Honesty: when no producer is wired, no chunk path exists at all. The UI
//! then reports `streaming: false` and serves committed-only replay — never a
//! client-side typewriter animation and never whole-S1 split into fake chunks.

use std::sync::Arc;

use serde::Serialize;
use shenko_store::Store;
use shenko_store::output_parts::{
    OutputPart, OutputPartAdmission, OutputPartCursor, StoredOutputPart,
};
use shenko_types::ids::EntityId;

/// One stream chunk as broadcast to browsers. `commit_ref` binds the chunk to
/// its ledger commit; `step` is the head step number at publish time so the
/// client can order stream traffic against committed steps without treating
/// either as the other's identity.
#[derive(Debug, Clone, Serialize)]
pub struct StreamChunkDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_content: Option<bool>,
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub role: &'static str,
    pub content: String,
    pub message_id: String,
    pub part_id: String,
    pub part_revision: String,
    pub chunk_seq: u64,
    pub terminal: bool,
    pub committed_only: bool,
    pub observed_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    pub step: u64,
    pub stream_id: String,
    pub request_id: String,
    pub attempt_id: String,
    pub commit_ref: String,
    /// Local replay position, separate from the immutable source commit.
    pub commit_seq: u64,
}

impl From<StoredOutputPart> for StreamChunkDto {
    /// Replay-path DTO: the stored part already carries every identity and
    /// the durable commit; `step` stays 0 because a pre-S1 part has no
    /// committed step number and the client must not invent one.
    fn from(stored: StoredOutputPart) -> Self {
        let part = stored.part;
        StreamChunkDto {
            web_content: part.kind.direct(),
            schema_version: 2,
            kind: "stream_part",
            role: "subject",
            content: part.content,
            message_id: part.message_id.to_string(),
            part_id: part.part_id,
            part_revision: part.part_revision,
            chunk_seq: part.chunk_seq,
            terminal: part.terminal,
            committed_only: true,
            // Never fabricate wall-clock `Utc::now()` for durable replay rows;
            // live publishes stamp real observation time in `StreamSink::dto`.
            observed_at: String::new(),
            recorded_at: Some(stored.created_at),
            step: 0,
            stream_id: part.stream_id.to_string(),
            request_id: part.request_id.to_string(),
            attempt_id: part.attempt_id.to_string(),
            commit_ref: stored.commit.to_string(),
            commit_seq: stored.commit_seq,
        }
    }
}

pub struct StreamSink {
    store: Arc<Store>,
    subject_id: EntityId,
    tx: tokio::sync::broadcast::Sender<StreamChunkDto>,
    reasoning_wake: tokio::sync::watch::Sender<()>,
    /// The tool calls of the request in flight. The next request replaces them.
    live_tools: tokio::sync::watch::Sender<LiveToolCalls>,
}

/// The tool calls a model is writing right now, held in memory only: once the
/// step commits, its own record carries them.
#[derive(Debug, Clone, Default)]
pub(crate) struct LiveToolCalls {
    pub origin: Option<shenko_store::output_parts::InspectStreamIdentity>,
    pub calls: Vec<LiveToolCall>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct LiveToolCall {
    pub index: u32,
    pub id: String,
    pub name: String,
    pub arguments: String,
    /// The model finished writing the arguments. It does not say the call ran.
    pub written: bool,
}

impl LiveToolCalls {
    fn apply(&mut self, origin: shenko_store::output_parts::InspectStreamIdentity,
        events: Vec<shenko_broker::stream::StreamEvent>) {
        use shenko_broker::stream::StreamEvent;
        if self.origin != Some(origin) {
            *self = Self { origin: Some(origin), calls: Vec::new() };
        }
        for event in events {
            let (StreamEvent::ToolUseStart { index, .. } | StreamEvent::ToolUseDelta { index, .. }
                | StreamEvent::ToolUseStop { index }) = event else { continue };
            let at = self.calls.iter().position(|call| call.index == index).unwrap_or_else(|| {
                self.calls.push(LiveToolCall { index, ..Default::default() });
                self.calls.len() - 1
            });
            let call = &mut self.calls[at];
            match event {
                StreamEvent::ToolUseStart { id, name, .. } => {
                    if !id.is_empty() { call.id = id; }
                    if !name.is_empty() { call.name = name; }
                }
                StreamEvent::ToolUseDelta { partial_json, .. } => call.arguments.push_str(&partial_json),
                _ => call.written = true,
            }
        }
    }
}

/// What one connection already has of the calls in flight, so each frame
/// carries only the new end of the arguments.
#[derive(Default)]
pub(crate) struct LiveToolCursor {
    origin: Option<shenko_store::output_parts::InspectStreamIdentity>,
    sent: Vec<(usize, bool)>,
}

impl LiveToolCursor {
    /// A frame whose `from` is 0 replaces what the client held of that call.
    pub(crate) fn frames(&mut self, live: &LiveToolCalls) -> Vec<serde_json::Value> {
        let Some(origin) = live.origin else { return Vec::new() };
        if self.origin != live.origin {
            *self = Self { origin: live.origin, sent: Vec::new() };
        }
        let mut frames = Vec::new();
        for (at, call) in live.calls.iter().enumerate() {
            let held = self.sent.get(at).copied();
            if held == Some((call.arguments.len(), call.written)) || call.name.is_empty() {
                continue;
            }
            let from = held.map_or(0, |(bytes, _)| bytes);
            self.sent.resize(self.sent.len().max(at + 1), (0, false));
            self.sent[at] = (call.arguments.len(), call.written);
            frames.push(serde_json::json!({
                "type": "inspect_tool_call", "schema_version": 2,
                "message_id": origin.message, "request_id": origin.request,
                "attempt_id": origin.attempt, "stream_id": origin.stream,
                "index": call.index, "call_id": call.id, "name": call.name,
                "from": from, "text": &call.arguments[from..], "written": call.written,
            }));
        }
        frames
    }
}

impl StreamSink {
    pub fn new(store: Arc<Store>, subject_id: EntityId, capacity: usize) -> Arc<Self> {
        let (tx, _) = tokio::sync::broadcast::channel(capacity.max(16));
        Arc::new(Self {
            store,
            subject_id,
            tx,
            reasoning_wake: tokio::sync::watch::channel(()).0,
            live_tools: tokio::sync::watch::channel(LiveToolCalls::default()).0,
        })
    }

    pub fn subscribe(&self) -> tokio::sync::broadcast::Receiver<StreamChunkDto> {
        self.tx.subscribe()
    }

    pub(crate) fn subscribe_reasoning(&self) -> tokio::sync::watch::Receiver<()> {
        self.reasoning_wake.subscribe()
    }

    pub(crate) fn subscribe_tool_calls(&self) -> tokio::sync::watch::Receiver<LiveToolCalls> {
        self.live_tools.subscribe()
    }

    /// Persist one ordered public-text chunk, then broadcast it. Replays do
    /// not rebroadcast (clients already applied the original or will receive
    /// it through the durable cursor). Conflicts never overwrite.
    pub fn publish(&self, part: &OutputPart) -> anyhow::Result<Option<shenko_types::commit::CommitRef>> {
        let step = self
            .store
            .load_subject(self.subject_id)
            .ok()
            .map(|(_, step)| step.step_no)
            .unwrap_or(0);
        match self.store.append_output_part(self.subject_id, part)? {
            OutputPartAdmission::Appended(commit) => {
                let _ = self.tx.send(self.dto(part, step, &commit));
                Ok(Some(commit))
            }
            OutputPartAdmission::Replayed(commit) => Ok(Some(commit)),
            OutputPartAdmission::Conflict => {
                Err(anyhow::anyhow!("output part conflict: same chunk_seq with different content"))
            }
        }
    }

    fn dto(
        &self,
        part: &OutputPart,
        step: u64,
        commit: &shenko_types::commit::CommitRef,
    ) -> StreamChunkDto {
        StreamChunkDto {
            web_content: part.kind.direct(),
            schema_version: 2,
            kind: "stream_part",
            role: "subject",
            content: part.content.clone(),
            message_id: part.message_id.to_string(),
            part_id: part.part_id.clone(),
            part_revision: part.part_revision.clone(),
            chunk_seq: part.chunk_seq,
            terminal: part.terminal,
            // Durable before visible: this chunk is a committed ledger fact.
            committed_only: true,
            observed_at: chrono::Utc::now().to_rfc3339(),
            recorded_at: None,
            step,
            stream_id: part.stream_id.to_string(),
            request_id: part.request_id.to_string(),
            attempt_id: part.attempt_id.to_string(),
            commit_ref: commit.to_string(),
            commit_seq: commit.seq.0,
        }
    }

    /// Durable resume after the last delivered row (`None` = beginning).
    /// The cursor includes the complete part key so a bounded page can
    /// continue within an imported commit, even when chunk numbers tie.
    /// Holes in chunk_seq are returned as-is; the client buffers and waits
    /// for the missing seq instead of patching text.
    pub fn parts_after(
        &self,
        after: Option<&OutputPartCursor>,
        limit: usize,
    ) -> anyhow::Result<Vec<StoredOutputPart>> {
        Ok(self
            .store
            .output_parts_after(self.subject_id, after, limit)?)
    }
}

/// The reader surface of a provider stream.
///
/// The broker publishes the public text of a stream here; every chunk is
/// written to the store BEFORE it is broadcast, so "durable" always precedes
/// "visible" and a reconnecting client resumes from a durable cursor instead
/// of a guessed snapshot.
///
/// The part identity is the one the committed projection also uses:
/// `message_id` is the step id and `part_id` is `text/0`. A client that
/// watched the stream therefore absorbs the committed message as the S1
/// binding instead of appending the same text twice.
pub struct UiPublicStreamSink {
    sink: Arc<StreamSink>,
}

impl UiPublicStreamSink {
    pub fn new(sink: Arc<StreamSink>) -> Self {
        Self { sink }
    }
}

impl shenko_broker::stream::InspectStreamSink for UiPublicStreamSink {
    fn append_reasoning(&self, request: EntityId, identity: &shenko_broker::stream::StreamIdentity,
        chunk_seq: u64, text: &str) -> Result<(), shenko_broker::stream::StreamSinkError> {
        use shenko_broker::stream::StreamSinkError;
        let message = identity.message_id.parse().map_err(|e| StreamSinkError::Publish(format!("invalid Inspect message: {e}")))?;
        let source = shenko_store::output_parts::InspectStreamIdentity { message, request,
            attempt: identity.attempt_id, stream: identity.stream_id };
        self.sink.store.append_inspect_reasoning(self.sink.subject_id, source, chunk_seq, text)
            .map_err(|e| StreamSinkError::Publish(e.to_string()))?;
        self.sink.reasoning_wake.send_replace(());
        Ok(())
    }

    fn show_tool_calls(&self, request: EntityId, identity: &shenko_broker::stream::StreamIdentity,
        events: Vec<shenko_broker::stream::StreamEvent>) {
        // Only a request that names its step can be shown beside that step.
        let Ok(message) = identity.message_id.parse() else { return };
        let origin = shenko_store::output_parts::InspectStreamIdentity { message, request,
            attempt: identity.attempt_id, stream: identity.stream_id };
        self.sink.live_tools.send_modify(|live| live.apply(origin, events));
    }
}

impl shenko_broker::stream::PublicStreamSink for UiPublicStreamSink {
    fn inspect_stream_sink(&self) -> Option<&dyn shenko_broker::stream::InspectStreamSink> { Some(self) }

    fn publish_text(
        &self,
        chunk: &shenko_broker::stream::PublicTextChunk,
    ) -> Result<(), shenko_broker::stream::StreamSinkError> {
        let message_id: shenko_types::ids::EntityId = chunk.message_id.parse().map_err(|error| {
            shenko_broker::stream::StreamSinkError::Publish(format!(
                "stream chunk names no usable message identity: {error}"
            ))
        })?;
        let part = shenko_store::output_parts::OutputPart {
            stream_id: chunk.stream_id,
            request_id: chunk.request_id,
            attempt_id: chunk.attempt_id,
            message_id,
            part_id: chunk.part_id.clone(),
            part_revision: "r1".to_string(),
            chunk_seq: chunk.chunk_seq,
            content: chunk.text.clone(),
            kind: match chunk.web_content { Some(true) => shenko_store::output_parts::OutputPartKind::WebContent, Some(false) => shenko_store::output_parts::OutputPartKind::InspectContent, None => shenko_store::output_parts::OutputPartKind::PublicText },
            // The committed decision carries the terminal truth; a streamed
            // chunk is not the end of the story.
            terminal: false,
        };
        self.sink
            .publish(&part)
            .map_err(|error| shenko_broker::stream::StreamSinkError::Publish(format!("{error:#}")))?;
        Ok(())
    }

    fn publish_terminal(
        &self,
        _request_id: shenko_types::ids::EntityId,
        _terminal: &shenko_broker::request::TerminationEvidence,
    ) -> Result<(), shenko_broker::stream::StreamSinkError> {
        // The terminal evidence belongs to the durable journal; the reader
        // surface learns that the step was committed from the committed lane,
        // which is the only place a terminal claim is true.
        // The stream is complete either way, so a failure here only leaves
        // earlier fragments unpacked until the next one ends.
        if let Err(error) = self.sink.store.pack_settled_fragments(self.sink.subject_id) {
            tracing::warn!(%error, "stream fragments were not packed");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_broker::stream::StreamEvent;

    /// Each frame carries only the new end of the arguments; a new request and
    /// a new connection start over.
    #[test]
    fn a_tool_call_reaches_inspect_while_it_is_written() {
        let origin = || shenko_store::output_parts::InspectStreamIdentity {
            message: EntityId::new(), request: EntityId::new(), attempt: EntityId::new(), stream: EntityId::new() };
        let delta = |text: &str| StreamEvent::ToolUseDelta { index: 0, partial_json: text.into() };
        let (first, mut live, mut cursor) = (origin(), LiveToolCalls::default(), LiveToolCursor::default());
        assert!(cursor.frames(&live).is_empty());
        live.apply(first, vec![
            StreamEvent::ToolUseStart { index: 0, id: "c1".into(), name: "task_bash_1_x".into() }, delta("{\"command\":")]);
        let frames = cursor.frames(&live);
        assert_eq!((frames[0]["from"].as_u64(), &frames[0]["text"]), (Some(0), &"{\"command\":".into()));
        live.apply(first, vec![delta("\"ls\"}"), StreamEvent::ToolUseStop { index: 0 }]);
        let frames = cursor.frames(&live);
        assert_eq!((&frames[0]["text"], &frames[0]["written"]), (&"\"ls\"}".into(), &true.into()));
        assert!(cursor.frames(&live).is_empty());
        assert_eq!(LiveToolCursor::default().frames(&live)[0]["text"], "{\"command\":\"ls\"}");
        live.apply(origin(), vec![StreamEvent::ToolUseStart { index: 0, id: "c2".into(), name: "reply".into() }]);
        let frames = cursor.frames(&live);
        assert_eq!((&frames[0]["name"], frames[0]["from"].as_u64()), (&"reply".into(), Some(0)));
    }
}
