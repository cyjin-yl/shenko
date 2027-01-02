//! Branch-journaled working notes for notes-backed context windows.
//!
//! The notebook is not a second transcript: it is a small, model-authored
//! working state. Each replacement is a journal revision of one branch scope,
//! and only the latest revision may enter a model context. A clearing
//! revision stays in the journal, so "reset" is a recorded fact and an older
//! note never resurfaces merely because a newer one was cleared.
//!
//! The journal owns two invariants the tool surface must not re-derive:
//!
//! * a note is bounded to [`MAX_NOTE_BYTES`] UTF-8 bytes, and an oversized
//!   write is refused before anything is appended, so the previous note stays
//!   exactly as it was;
//! * a replacement names the revision it read. A stale expected revision is
//!   refused instead of overwriting another writer's note.
use serde::{Deserialize, Serialize};
use shenko_types::ids::EntityId;
use shenko_types::object::ObjectRef;

use crate::history::StorageError;
use crate::registry::RolloverRequest;

/// Longest note a journal entry may carry, in UTF-8 bytes (not characters).
pub const MAX_NOTE_BYTES: usize = 16_384;

/// Usage percentage above which reminders advise trimming/replacing instead of
/// blindly appending more text.
pub const NOTE_HIGH_USAGE_PERCENT: usize = 75;

/// Maximum Unicode scalar values kept per section label inside inline prompt summaries.
pub const MAX_SECTION_SUMMARY_LABEL_CHARS: usize = 48;

/// Maximum UTF-8 bytes emitted by [`format_section_size_summary`] so single
/// giant headings or hundreds of sections never bloat per-step prompts.
pub const MAX_SECTION_SUMMARY_BYTES: usize = 512;

/// UTF-8 byte breakdown of one block in a working notebook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteSectionSize {
    /// Exact section title accepted by `upsert_section` / `remove_section`,
    /// or `None` for preamble text before the first `## ` heading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub section: Option<String>,
    /// Human-readable label (`section` title, or `"(前言/无标题)"` for preamble).
    pub label: String,
    /// UTF-8 byte length of this block (including its `## <title>` heading).
    pub bytes: usize,
    /// Integer percentage of [`MAX_NOTE_BYTES`] occupied by this block.
    pub percent: usize,
}

/// Live branch notebook state snapshot used in per-step context reminders.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotebookStatusSnapshot {
    /// Latest journal revision (`0` when no revision has been written yet).
    pub revision: u64,
    /// Whether the latest revision is visible (`false` when empty or cleared).
    pub visible: bool,
    /// UTF-8 byte length of the visible note (`0` when absent or cleared).
    pub bytes: usize,
    /// Maximum allowed UTF-8 bytes ([`MAX_NOTE_BYTES`]).
    pub limit_bytes: usize,
    /// Integer percentage of `limit_bytes` currently used.
    pub usage_percent: usize,
    /// Per-section UTF-8 byte breakdown of the visible note, largest first.
    pub sections: Vec<NoteSectionSize>,
}

impl NotebookStatusSnapshot {
    /// Build a live snapshot from the newest journal head revision.
    pub fn from_head(head: Option<&NoteRevision>) -> Self {
        match head {
            None => Self {
                revision: 0,
                visible: false,
                bytes: 0,
                limit_bytes: MAX_NOTE_BYTES,
                usage_percent: 0,
                sections: Vec::new(),
            },
            Some(note) if !note.visible => Self {
                revision: note.revision,
                visible: false,
                bytes: 0,
                limit_bytes: MAX_NOTE_BYTES,
                usage_percent: 0,
                sections: Vec::new(),
            },
            Some(note) => {
                let bytes = note.text.len();
                Self {
                    revision: note.revision,
                    visible: true,
                    bytes,
                    limit_bytes: MAX_NOTE_BYTES,
                    usage_percent: note_usage_percent(bytes),
                    sections: notebook_section_sizes(&note.text),
                }
            }
        }
    }

    /// Whether the visible note exceeds [`NOTE_HIGH_USAGE_PERCENT`] of [`MAX_NOTE_BYTES`].
    pub fn is_high_usage(&self) -> bool {
        self.visible && note_is_high_usage(self.bytes)
    }
}

/// Integer floor percentage of [`MAX_NOTE_BYTES`] occupied by `bytes`.
pub fn note_usage_percent(bytes: usize) -> usize {
    bytes.saturating_mul(100) / MAX_NOTE_BYTES
}

/// Whether `bytes` exceeds [`NOTE_HIGH_USAGE_PERCENT`] (75%) of [`MAX_NOTE_BYTES`].
pub fn note_is_high_usage(bytes: usize) -> bool {
    bytes.saturating_mul(100) > MAX_NOTE_BYTES.saturating_mul(NOTE_HIGH_USAGE_PERCENT)
}

/// Media type of a registered notebook revision's content. Note text is UTF-8
/// by construction (the byte bound is checked on the encoded string).
pub const NOTE_MEDIA_TYPE: &str = "text/plain; charset=utf-8";

/// Who wrote a note revision. The label is provenance, not authority: a fork
/// copy is not a model note, and a reset is not a replacement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteSource {
    /// Written through the installed notebook tool.
    Tool,
    /// A reset: the visible notebook ends here, earlier revisions stay.
    Reset,
    /// Copied from the source branch when this branch was forked from it.
    Fork,
    /// Written by the runtime while bootstrapping a scope.
    Bootstrap,
}

impl NoteSource {
    /// Stable journal label. Readers never parse a free-form string.
    pub fn label(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Reset => "reset",
            Self::Fork => "fork",
            Self::Bootstrap => "bootstrap",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "tool" => Some(Self::Tool),
            "reset" => Some(Self::Reset),
            "fork" => Some(Self::Fork),
            "bootstrap" => Some(Self::Bootstrap),
            _ => None,
        }
    }
}

/// One journaled note revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteRevision {
    pub scope_id: EntityId,
    pub revision: u64,
    /// The note text. Empty on a clearing revision.
    pub text: String,
    pub source: NoteSource,
    pub written_at_ms: i64,
    /// Whether this revision is the model-visible notebook. A clearing
    /// revision is journaled with `visible: false`.
    pub visible: bool,
}

impl NoteRevision {
    pub fn is_clear(&self) -> bool {
        !self.visible
    }
}

/// Why a note read or write failed. A failed write never changes the journal.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum NotesError {
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error("note of {bytes} UTF-8 bytes exceeds the {limit}-byte limit; the previous note is unchanged")]
    Oversize { bytes: usize, limit: usize },
    #[error("note revision {expected} is no longer the head; the journal is at {current:?}")]
    StaleRevision { expected: u64, current: Option<u64> },
    #[error("note journal belongs to scope {expected}, not {actual}")]
    ScopeMismatch { expected: EntityId, actual: EntityId },
    #[error("a visible note cannot be empty; clear it instead of replacing it with nothing")]
    Empty,
    #[error("this scope already journaled revision {revision}; a fork copy cannot rewrite its history")]
    AlreadyJournaled { revision: u64 },
}

/// Read and append access to one branch's note journal.
///
/// `revision` 0 means "this scope has no note yet". Both writers take the
/// expected revision, so two concurrent tools cannot silently overwrite each
/// other; the refusal reports the current head so the caller can re-read.
pub trait NotesJournal: Send + Sync {
    /// The branch scope this journal belongs to.
    fn scope_id(&self) -> EntityId;

    /// The newest revision, visible or cleared.
    fn head(&self) -> Result<Option<NoteRevision>, NotesError>;

    /// The notebook a model context may show: the newest revision only, and
    /// nothing at all when that newest revision is a clear.
    fn visible(&self) -> Result<Option<NoteRevision>, NotesError> {
        Ok(self.head()?.filter(|note| note.visible))
    }

    /// Bounded page of revisions, newest first.
    fn revisions(&self, limit: u64) -> Result<Vec<NoteRevision>, NotesError>;

    /// One retained revision, or `None` when the journal never recorded it.
    ///
    /// This is the explicit-version read: the retained originals stay
    /// readable, and nothing replaces them with a summary.
    fn revision(&self, revision: u64) -> Result<Option<NoteRevision>, NotesError> {
        if revision == 0 {
            return Ok(None);
        }
        Ok(self
            .revisions(revision.saturating_add(1))?
            .into_iter()
            .find(|note| note.revision == revision))
    }

    /// The content reference of one retained revision (content is
    /// immutable and addressed by digest).
    ///
    /// A store-backed journal seals the retained bytes into the content store
    /// and returns the `ObjectRef`; sealing is idempotent and never rewrites
    /// the journal row. A journal without a content store returns `None`
    /// instead of fabricating a reference.
    fn content(&self, revision: u64) -> Result<Option<ObjectRef>, NotesError> {
        let _ = revision;
        Ok(None)
    }

    /// Replace the notebook. The text must be non-empty and within the size
    /// bound; the check runs before the journal is touched.
    fn replace(
        &self,
        expected_revision: u64,
        text: &str,
        source: NoteSource,
    ) -> Result<NoteRevision, NotesError>;

    /// End the visible notebook without deleting its revisions.
    fn clear(&self, expected_revision: u64) -> Result<NoteRevision, NotesError>;

    /// Carry the source scope's visible notebook into this scope, as a real
    /// journal revision with fork provenance. Returns the adopted revision, or
    /// `None` when the source has no visible note. Refuses when this scope
    /// already journaled a revision, so a later call cannot rewrite history.
    fn adopt_from(&self, source: &dyn NotesJournal) -> Result<Option<NoteRevision>, NotesError>;
}

/// The note text a model context may show for this journal, or `None`.
pub fn visible_note_text(journal: &dyn NotesJournal) -> Result<Option<String>, NotesError> {
    Ok(journal.visible()?.filter(|note| !note.text.is_empty()).map(|note| note.text))
}

/// Normalize a Markdown section title for `upsert_section` / `remove_section`.
/// Leading `#` markers and surrounding whitespace are stripped; empty or
/// multi-line titles are rejected.
pub fn normalize_section_title(title: &str) -> Option<String> {
    let stripped = title.trim().trim_start_matches('#').trim();
    if stripped.is_empty() || stripped.contains('\n') || stripped.contains('\r') {
        return None;
    }
    Some(stripped.to_string())
}

/// Parse a notebook body into `(preamble, sections)` where each section starts
/// with a top-level `## <title>` line outside fenced code blocks.
fn split_notebook_sections(existing: &str) -> (String, Vec<(String, String)>) {
    let mut preamble = Vec::<&str>::new();
    let mut sections: Vec<(String, Vec<&str>)> = Vec::new();
    let mut in_fence = false;
    for line in existing.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence
            && let Some(rest) = line.strip_prefix("## ")
            && let Some(title) = normalize_section_title(rest)
        {
            sections.push((title, Vec::new()));
            continue;
        }
        if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        } else {
            preamble.push(line);
        }
    }
    let preamble_text = preamble.join("\n").trim().to_string();
    let parsed = sections
        .into_iter()
        .map(|(title, lines)| (title, lines.join("\n").trim().to_string()))
        .collect();
    (preamble_text, parsed)
}

fn render_notebook_sections(preamble: &str, sections: &[(String, String)]) -> String {
    let mut blocks = Vec::new();
    if !preamble.trim().is_empty() {
        blocks.push(preamble.trim().to_string());
    }
    for (title, body) in sections {
        if body.trim().is_empty() {
            blocks.push(format!("## {title}"));
        } else {
            blocks.push(format!("## {title}\n{}", body.trim()));
        }
    }
    blocks.join("\n\n")
}

/// Non-destructively append `addition` to an existing notebook body.
pub fn merge_note_append(existing: &str, addition: &str) -> String {
    let addition = addition.trim();
    if existing.trim().is_empty() {
        addition.to_string()
    } else {
        format!("{}\n\n{addition}", existing.trim_end())
    }
}

/// Update or append a single `## <section>` block while keeping the preamble
/// and every other section untouched.
pub fn merge_note_upsert_section(existing: &str, section: &str, body: &str) -> Option<String> {
    let target = normalize_section_title(section)?;
    let (preamble, mut sections) = split_notebook_sections(existing);
    if let Some((_, slot)) = sections.iter_mut().find(|(title, _)| title == &target) {
        *slot = body.trim().to_string();
    } else {
        sections.push((target, body.trim().to_string()));
    }
    Some(render_notebook_sections(&preamble, &sections))
}

/// Remove a single `## <section>` block while keeping the preamble and every
/// other section untouched. Returns `None` when the section was not found.
pub fn merge_note_remove_section(existing: &str, section: &str) -> Option<String> {
    let target = normalize_section_title(section)?;
    let (preamble, mut sections) = split_notebook_sections(existing);
    let before = sections.len();
    sections.retain(|(title, _)| title != &target);
    if sections.len() == before {
        return None;
    }
    Some(render_notebook_sections(&preamble, &sections))
}

/// Compute per-section UTF-8 byte sizes for a notebook body using exact
/// original byte spans (preserving inter-section blank lines and separators so
/// the sum of returned block bytes equals `text.len()`), sorted from largest
/// to smallest (breaking ties by original document order).
pub fn notebook_section_sizes(text: &str) -> Vec<NoteSectionSize> {
    if text.trim().is_empty() {
        return Vec::new();
    }
    let mut heading_starts: Vec<(String, usize)> = Vec::new();
    let mut in_fence = false;
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        let line = chunk.strip_suffix('\n').unwrap_or(chunk);
        let line = line.strip_suffix('\r').unwrap_or(line);
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
        }
        if !in_fence
            && let Some(rest) = line.strip_prefix("## ")
            && let Some(title) = normalize_section_title(rest)
        {
            heading_starts.push((title, offset));
        }
        offset += chunk.len();
    }
    if heading_starts.is_empty() {
        let bytes = text.len();
        return vec![NoteSectionSize {
            section: None,
            label: "(前言/无标题)".into(),
            bytes,
            percent: note_usage_percent(bytes),
        }];
    }

    let mut out = Vec::with_capacity(heading_starts.len() + 1);
    let first_start = heading_starts[0].1;
    let first_section_start = if first_start > 0 && !text[..first_start].trim().is_empty() {
        out.push(NoteSectionSize {
            section: None,
            label: "(前言/无标题)".into(),
            bytes: first_start,
            percent: note_usage_percent(first_start),
        });
        first_start
    } else {
        // Only leading whitespace precedes the first heading: include it in the
        // first section span so total bytes equal `text.len()` without inventing
        // an empty preamble block.
        0
    };

    for (index, (title, raw_start)) in heading_starts.iter().enumerate() {
        let start = if index == 0 {
            first_section_start
        } else {
            *raw_start
        };
        let end = heading_starts
            .get(index + 1)
            .map_or(text.len(), |(_, next_start)| *next_start);
        let bytes = end.saturating_sub(start);
        out.push(NoteSectionSize {
            section: Some(title.clone()),
            label: title.clone(),
            bytes,
            percent: note_usage_percent(bytes),
        });
    }
    out.sort_by_key(|entry| std::cmp::Reverse(entry.bytes));
    out
}

/// Safely truncate a section label to at most `max_chars` Unicode scalar values.
pub fn truncate_section_label(label: &str, max_chars: usize) -> std::borrow::Cow<'_, str> {
    if max_chars == 0 {
        return std::borrow::Cow::Borrowed("");
    }
    let mut chars = label.chars();
    let mut end_byte = 0usize;
    let mut count = 0usize;
    let mut prev_end = 0usize;
    for ch in chars.by_ref() {
        count += 1;
        if count == max_chars {
            prev_end = end_byte;
        }
        end_byte += ch.len_utf8();
        if count == max_chars {
            break;
        }
    }
    if chars.next().is_none() {
        std::borrow::Cow::Borrowed(label)
    } else if max_chars == 1 {
        std::borrow::Cow::Borrowed("…")
    } else {
        std::borrow::Cow::Owned(format!("{}…", &label[..prev_end]))
    }
}

/// Render a strictly bounded inline summary of per-section UTF-8 byte sizes.
///
/// Both single-label length (<= [`MAX_SECTION_SUMMARY_LABEL_CHARS`] chars) and
/// total output length (<= [`MAX_SECTION_SUMMARY_BYTES`] UTF-8 bytes) are
/// capped so giant headings or thousands of sections never bloat prompts.
pub fn format_section_size_summary(sections: &[NoteSectionSize], max_items: usize) -> String {
    if sections.is_empty() {
        return "无小节".into();
    }
    let limit = max_items.max(1).min(sections.len());
    let sep = "、";
    let mut parts: Vec<String> = Vec::with_capacity(limit + 1);
    let mut used_bytes = 0usize;

    for (index, entry) in sections.iter().take(limit).enumerate() {
        let label = truncate_section_label(&entry.label, MAX_SECTION_SUMMARY_LABEL_CHARS);
        let formatted = format!("{label} ({} 字节/{}%)", entry.bytes, entry.percent);
        let rem_count_after = sections.len().saturating_sub(index + 1);
        let rem_bytes_after: usize = sections[index + 1..].iter().map(|s| s.bytes).sum();
        let tail_reserve = if rem_count_after > 0 {
            sep.len() + format!("其余 {rem_count_after} 节共 {rem_bytes_after} 字节").len()
        } else {
            0
        };
        let sep_len = if parts.is_empty() { 0 } else { sep.len() };
        if used_bytes + sep_len + formatted.len() + tail_reserve <= MAX_SECTION_SUMMARY_BYTES {
            used_bytes += sep_len + formatted.len();
            parts.push(formatted);
        } else {
            if parts.is_empty() {
                let stats = format!(" ({} 字节/{}%)", entry.bytes, entry.percent);
                let avail = MAX_SECTION_SUMMARY_BYTES
                    .saturating_sub(stats.len())
                    .saturating_sub(tail_reserve);
                let mut prefix = String::new();
                for ch in entry.label.chars() {
                    if prefix.len() + ch.len_utf8() + '…'.len_utf8() > avail {
                        break;
                    }
                    prefix.push(ch);
                }
                if !prefix.is_empty() {
                    prefix.push('…');
                }
                parts.push(format!("{prefix}{stats}"));
            }
            break;
        }
    }

    let shown = parts.len();
    if shown < sections.len() {
        let rem_count = sections.len() - shown;
        let rem_bytes: usize = sections[shown..].iter().map(|entry| entry.bytes).sum();
        let tail = format!("其余 {rem_count} 节共 {rem_bytes} 字节");
        if used_bytes + sep.len() + tail.len() <= MAX_SECTION_SUMMARY_BYTES {
            parts.push(tail);
        }
    }
    parts.join(sep)
}

/// Format an objective one-line live notebook status for per-step reminders.
pub fn format_notebook_status_line(status: &NotebookStatusSnapshot) -> String {
    if status.revision == 0 {
        return format!(
            "尚未建立工作笔记（revision=0，已用 0/{} 字节）；首次写入请传 expected_revision=0（注意这是笔记 revision，不是事件 seq）。",
            status.limit_bytes,
        );
    }
    if !status.visible {
        return format!(
            "当前工作笔记已清空（最新 revision={}，已用 0/{} 字节）；再次写入请传 expected_revision={}（不要传 0，也不要传事件 seq）。",
            status.revision, status.limit_bytes, status.revision,
        );
    }
    if status.is_high_usage() {
        let mut line = format!(
            "当前工作笔记 revision={}，已用 {}/{} 字节（{}%，已超过 {}% 上限，继续 append 容易触发 note_oversize，建议优先用 remove_section / upsert_section 整理精简；增量操作（upsert_section / remove_section / append）无需先 read，可直接传 expected_revision={}，注意这是笔记 revision，不是事件 seq；仅在需要整篇 replace 且尚未读过 revision={} 完整正文时才需先 read 确认最新内容再重写，以免覆盖未读修改）。",
            status.revision,
            status.bytes,
            status.limit_bytes,
            status.usage_percent,
            NOTE_HIGH_USAGE_PERCENT,
            status.revision,
            status.revision,
        );
        if !status.sections.is_empty() {
            line.push_str("当前各小节体积：");
            line.push_str(&format_section_size_summary(&status.sections, 6));
            line.push('。');
        }
        return line;
    }
    format!(
        "当前工作笔记 revision={}，已用 {}/{} 字节（{}%）；增量操作（upsert_section / remove_section / append）无需先 read，可直接传 expected_revision={}（注意这是笔记 revision，不是事件 seq；若窗头快照版本号更旧，以这里的最新 revision 为准）；仅在需要整篇 replace 且尚未读过 revision={} 完整正文时才需先 read 确认最新内容再重写，以免覆盖未读修改。",
        status.revision,
        status.bytes,
        status.limit_bytes,
        status.usage_percent,
        status.revision,
        status.revision,
    )
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_millis() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MemoryState {
    scope_id: EntityId,
    revisions: Vec<NoteRevision>,
}

/// In-process journal for strategies and tests without a durable store.
pub struct MemoryNotesJournal {
    state: parking_lot::Mutex<MemoryState>,
}

impl MemoryNotesJournal {
    pub fn new(scope_id: EntityId) -> Self {
        Self {
            state: parking_lot::Mutex::new(MemoryState { scope_id, revisions: Vec::new() }),
        }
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
        let mut state = self.state.lock();
        let current = state.revisions.last().map(|note| note.revision);
        if current.unwrap_or(0) != expected_revision {
            return Err(NotesError::StaleRevision { expected: expected_revision, current });
        }
        let revision = NoteRevision {
            scope_id: state.scope_id,
            revision: current.map_or(1, |revision| revision + 1),
            text,
            source,
            written_at_ms: now_ms(),
            visible,
        };
        state.revisions.push(revision.clone());
        Ok(revision)
    }
}

impl NotesJournal for MemoryNotesJournal {
    fn scope_id(&self) -> EntityId {
        self.state.lock().scope_id
    }

    fn head(&self) -> Result<Option<NoteRevision>, NotesError> {
        Ok(self.state.lock().revisions.last().cloned())
    }

    fn revisions(&self, limit: u64) -> Result<Vec<NoteRevision>, NotesError> {
        let state = self.state.lock();
        Ok(state.revisions.iter().rev().take(limit as usize).cloned().collect())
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
        let text = note.text;
        if text.trim().is_empty() {
            return Ok(None);
        }
        self.append(0, text, NoteSource::Fork, true).map(Some)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revisions_are_compare_and_append_and_clear_does_not_resurrect() {
        let journal = MemoryNotesJournal::new(EntityId::new());
        assert_eq!(journal.visible().unwrap(), None);
        let first = journal.replace(0, "working state", NoteSource::Tool).unwrap();
        assert_eq!(first.revision, 1);
        assert!(journal.replace(0, "stale write", NoteSource::Tool).is_err());
        let cleared = journal.clear(1).unwrap();
        assert_eq!(cleared.revision, 2);
        assert_eq!(journal.head().unwrap().unwrap().revision, 2);
        assert_eq!(journal.visible().unwrap(), None);
        assert_eq!(journal.revisions(10).unwrap().len(), 2);
    }

    #[test]
    fn oversize_write_leaves_the_previous_note_untouched() {
        let journal = MemoryNotesJournal::new(EntityId::new());
        journal.replace(0, "kept", NoteSource::Tool).unwrap();
        let oversized = "x".repeat(MAX_NOTE_BYTES + 1);
        assert_eq!(
            journal.replace(1, &oversized, NoteSource::Tool),
            Err(NotesError::Oversize { bytes: MAX_NOTE_BYTES + 1, limit: MAX_NOTE_BYTES })
        );
        assert_eq!(journal.visible().unwrap().unwrap().text, "kept");
        // The byte limit is bytes, not characters: a note of exactly the
        // limit in multi-byte text is admitted only when it fits in bytes.
        let cjk = "汉".repeat(MAX_NOTE_BYTES / 3);
        assert_eq!(journal.replace(1, &cjk, NoteSource::Tool).unwrap().revision, 2);
    }

    #[test]
    fn fork_copies_the_source_visible_note_once() {
        let source = MemoryNotesJournal::new(EntityId::new());
        source.replace(0, "branch state", NoteSource::Tool).unwrap();
        let fork = MemoryNotesJournal::new(EntityId::new());
        let adopted = fork.adopt_from(&source).unwrap().unwrap();
        assert_eq!(adopted.source, NoteSource::Fork);
        assert_eq!(adopted.text, "branch state");
        assert!(fork.adopt_from(&source).is_err());
        source.clear(1).unwrap();
        let second = MemoryNotesJournal::new(EntityId::new());
        assert_eq!(second.adopt_from(&source).unwrap(), None);
    }

    #[test]
    fn notebook_status_and_section_sizes_cover_empty_cleared_and_high_usage() {
        let empty = NotebookStatusSnapshot::from_head(None);
        assert_eq!((empty.revision, empty.visible, empty.bytes, empty.usage_percent), (0, false, 0, 0));
        assert!(!empty.is_high_usage());
        let empty_reminder = crate::format_rollover_reminder(Some(&empty));
        assert!(empty_reminder.contains("尚未建立工作笔记（revision=0"), "{empty_reminder}");

        let scope = EntityId::new();
        let cleared_rev = NoteRevision {
            scope_id: scope,
            revision: 4,
            text: String::new(),
            source: NoteSource::Reset,
            written_at_ms: 1,
            visible: false,
        };
        let cleared = NotebookStatusSnapshot::from_head(Some(&cleared_rev));
        assert_eq!((cleared.revision, cleared.visible, cleared.bytes), (4, false, 0));
        let cleared_line = format_notebook_status_line(&cleared);
        assert!(cleared_line.contains("expected_revision=4"), "{cleared_line}");

        let body = format!(
            "前言概览\n\n## 小节一\n```md\n## 代码块内不算标题\n```\n正文\n\n## 大体积归档\n{}",
            "记录".repeat(2200),
        );
        assert!(body.len() > (MAX_NOTE_BYTES * 3) / 4 && body.len() <= MAX_NOTE_BYTES);
        let rev12 = NoteRevision {
            scope_id: scope,
            revision: 12,
            text: body.clone(),
            source: NoteSource::Tool,
            written_at_ms: 2,
            visible: true,
        };
        let high = NotebookStatusSnapshot::from_head(Some(&rev12));
        assert!(high.is_high_usage());
        assert_eq!(high.sections.len(), 3, "{:?}", high.sections);
        // Exact original-span accounting: sum of section bytes equals exact UTF-8 byte length including blank lines.
        let span_sum: usize = high.sections.iter().map(|s| s.bytes).sum();
        assert_eq!(span_sum, body.len());
        assert_eq!(high.sections[0].section.as_deref(), Some("大体积归档"));
        assert!(high.sections.iter().any(|s| s.section.is_none() && s.label == "(前言/无标题)"));
        assert!(high.sections.iter().all(|s| s.label != "代码块内不算标题"));

        let reminder = crate::format_rollover_reminder(Some(&high));
        assert!(reminder.contains("revision=12"), "{reminder}");
        assert!(reminder.contains(&format!("{}/{}", body.len(), MAX_NOTE_BYTES)), "{reminder}");
        assert!(reminder.contains("75%") && reminder.contains("upsert_section"), "{reminder}");
        assert!(reminder.contains("大体积归档"), "{reminder}");
        assert!(reminder.contains("先 read 确认最新内容"), "{reminder}");

        // Giant single 4000-byte heading is safely truncated and bounded in both summary and status line.
        let giant_title = "超长标题段".repeat(270); // > 4000 UTF-8 bytes
        assert!(giant_title.len() > 4000);
        let giant_body = format!(
            "## {giant_title}\n{}\n\n\n## 次要小节\n补充说明。",
            "明细。".repeat(1000),
        );
        let giant_sizes = notebook_section_sizes(&giant_body);
        assert_eq!(giant_sizes.iter().map(|s| s.bytes).sum::<usize>(), giant_body.len());
        let summary = format_section_size_summary(&giant_sizes, 6);
        assert!(summary.len() <= MAX_SECTION_SUMMARY_BYTES, "summary too large: {} bytes", summary.len());
        assert!(summary.contains('…'), "{summary}");
        let giant_rev = NoteRevision {
            scope_id: scope,
            revision: 13,
            text: giant_body,
            source: NoteSource::Tool,
            written_at_ms: 3,
            visible: true,
        };
        let giant_line = format_notebook_status_line(&NotebookStatusSnapshot::from_head(Some(&giant_rev)));
        assert!(giant_line.len() < 1200, "status line unbounded: {} bytes", giant_line.len());
        assert!(giant_line.contains("先 read 确认最新内容"), "{giant_line}");
    }
}

/// Durable arm/answer of an explicit rollover request.
///
/// The journal makes "start a new window at the next safe boundary" a fact
/// that outlives the process that armed it. It stores no window and never
/// cuts history: only the adoption of a committed window marks it answered.
pub trait RolloverJournal: Send + Sync {
    fn scope_id(&self) -> EntityId;

    /// Arm the request. An already pending request is returned unchanged, so
    /// a repeated tool call cannot stack windows.
    fn request(&self, requested_at_ms: i64) -> Result<RolloverRequest, NotesError>;

    /// The pending request, if any. An answered request is not pending.
    fn pending(&self) -> Result<Option<RolloverRequest>, NotesError>;

    /// Record the committed window that answered the pending request.
    /// Returns whether a pending request existed; an answered request keeps
    /// its original window.
    fn consume(&self, window: EntityId) -> Result<bool, NotesError>;
}

/// In-process rollover journal for strategies and tests without a store.
pub struct MemoryRolloverJournal {
    scope_id: EntityId,
    state: parking_lot::Mutex<Option<(RolloverRequest, Option<EntityId>)>>,
}

impl MemoryRolloverJournal {
    pub fn new(scope_id: EntityId) -> Self {
        Self { scope_id, state: parking_lot::Mutex::new(None) }
    }
}

impl RolloverJournal for MemoryRolloverJournal {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn request(&self, requested_at_ms: i64) -> Result<RolloverRequest, NotesError> {
        let mut state = self.state.lock();
        if let Some((request, None)) = state.as_ref() {
            return Ok(request.clone());
        }
        let request = RolloverRequest {
            request_id: EntityId::new(),
            scope_id: self.scope_id,
            requested_at_ms,
        };
        *state = Some((request.clone(), None));
        Ok(request)
    }

    fn pending(&self) -> Result<Option<RolloverRequest>, NotesError> {
        Ok(self
            .state
            .lock()
            .as_ref()
            .filter(|(_, consumed)| consumed.is_none())
            .map(|(request, _)| request.clone()))
    }

    fn consume(&self, window: EntityId) -> Result<bool, NotesError> {
        let mut state = self.state.lock();
        match state.as_mut() {
            Some((_, consumed @ None)) => {
                *consumed = Some(window);
                Ok(true)
            }
            _ => Ok(false),
        }
    }
}

/// Durable once-per-window answer of the notes strategy's reminder.
///
/// The reminder is prompt material, not a window: this journal records only
/// that the committed window the model is looking at already received its one
/// reminder, so a process that restarts inside the same window cannot show it
/// twice. It never answers an explicit rollover request — that fact has its
/// own journal — and it never cuts history.
///
/// The key is the committed window, not a step or a request: a window gets at
/// most one reminder however many steps it spans, and a new committed window
/// is a new opportunity.
pub trait ReminderJournal: Send + Sync {
    /// The branch scope this journal belongs to.
    fn scope_id(&self) -> EntityId;

    /// Whether this committed window already received its reminder.
    fn issued(&self, window: EntityId) -> Result<bool, NotesError>;

    /// Record the window as reminded under the installation `policy_epoch`.
    /// Returns whether this call created the record; `false` means the
    /// window was already recorded and the original record is unchanged.
    fn mark_issued(&self, window: EntityId, policy_epoch: u64) -> Result<bool, NotesError>;
}

/// In-process reminder journal for strategies and tests without a store.
pub struct MemoryReminderJournal {
    scope_id: EntityId,
    issued: parking_lot::Mutex<std::collections::BTreeMap<EntityId, u64>>,
}

impl MemoryReminderJournal {
    pub fn new(scope_id: EntityId) -> Self {
        Self { scope_id, issued: parking_lot::Mutex::new(std::collections::BTreeMap::new()) }
    }
}

impl ReminderJournal for MemoryReminderJournal {
    fn scope_id(&self) -> EntityId {
        self.scope_id
    }

    fn issued(&self, window: EntityId) -> Result<bool, NotesError> {
        Ok(self.issued.lock().contains_key(&window))
    }

    fn mark_issued(&self, window: EntityId, policy_epoch: u64) -> Result<bool, NotesError> {
        Ok(self.issued.lock().insert(window, policy_epoch).is_none())
    }
}
