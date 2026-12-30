//! Pages: where a remembered note becomes readable.
//!
//! The ledger keeps every note as it was written. What the subject reads and
//! searches is a page: the one it named, or the page of that day. A note that
//! a later one replaces is replaced where it stands; a forgotten note leaves
//! its page. Text the subject has since rewritten on a page is its own and is
//! never touched here.
use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{Result, anyhow};
use chrono::{DateTime, Local, NaiveDateTime, Utc};
use shenko_store::{
    ENTRY_FILE_PREFIX, MEMORY_DOC_OP_REVISE, MemoryDocumentMigrationUpdate, MemoryDocumentRecord, MemoryEntry,
};
use shenko_types::ids::EntityId;

use crate::document::{
    MemoryDocumentChangeRequest, MemoryDocumentFileChange, MemoryDocumentPublishOutcome, MemoryDocumentStore,
};

/// A page this long continues on the next one: writing one note rewrites the
/// whole page, and a page is meant to be read in one go.
const PAGE_BYTES: usize = 32 * 1024;

const HEADING_TIME: &str = "%Y-%m-%d %H:%M";

/// What one pass did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PageOutcome {
    pub written: usize,
    pub removed: usize,
    pub failed: usize,
}

/// The work of one page.
#[derive(Default)]
struct PageWork {
    add: Vec<MemoryEntry>,
    remove: Vec<MemoryEntry>,
    /// Files of their own that the notes above lived in before.
    files: Vec<String>,
    /// Other pages that hold a copy of a note to remove.
    copies: BTreeSet<String>,
}

fn local_time(entry: &MemoryEntry) -> DateTime<Local> {
    DateTime::<Utc>::from_timestamp_millis(entry.created_at_ms).unwrap_or_default().with_timezone(&Local)
}

fn day_page(entry: &MemoryEntry) -> String {
    format!("journal/{}.md", local_time(entry).format("%Y-%m-%d"))
}

fn marker(entry_id: EntityId) -> String {
    format!("<!-- {entry_id} -->")
}

/// Everything of a note after its heading line.
fn note_body(entry: &MemoryEntry) -> String {
    format!("\n\n{}\n", shenko_store::note_text(entry))
}

/// What a heading says after its time.
fn heading_kind(entry: &MemoryEntry) -> String {
    if entry.kind == "note" { String::new() } else { format!(" · {}", entry.kind) }
}

fn note(entry: &MemoryEntry) -> String {
    let time = local_time(entry).format(HEADING_TIME);
    format!("## {time}{} {}{}", heading_kind(entry), marker(entry.entry_id), note_body(entry))
}

/// The bytes of a note on a page, while they are still the ones written here.
/// The subject may have copied it: a rewritten copy does not hide a plain one.
fn find_note(text: &str, entry: &MemoryEntry) -> Option<std::ops::Range<usize>> {
    let marker = marker(entry.entry_id);
    text.match_indices(&marker).find_map(|(at, _)| note_at(text, entry, at, &marker))
}

fn note_at(text: &str, entry: &MemoryEntry, at: usize, marker: &str) -> Option<std::ops::Range<usize>> {
    let start = text[..at].rfind('\n').map_or(0, |newline| newline + 1);
    // Any time will do: the machine's time zone may have changed since.
    let time = text[start..at].strip_prefix("## ")?.strip_suffix(' ')?.strip_suffix(&heading_kind(entry))?;
    NaiveDateTime::parse_from_str(time, HEADING_TIME).ok()?;
    let rest = at + marker.len();
    let body = note_body(entry);
    text[rest..].starts_with(&body).then(|| start..rest + body.len())
}

fn append(text: &mut String, note: &str) {
    if !text.is_empty() {
        while !text.ends_with("\n\n") {
            text.push('\n');
        }
    }
    text.push_str(note);
}

/// Where a note is now: the page its journal names while it is still there.
fn home<'a>(places: &'a HashMap<EntityId, Vec<String>>, id: EntityId, held: Option<&str>) -> Option<&'a String> {
    let pages = places.get(&id)?;
    pages.iter().find(|page| Some(page.as_str()) == held).or_else(|| pages.first())
}

/// `people/小明.md` continues on `people/小明-2.md`.
fn part_path(page: &str, part: usize) -> String {
    if part == 1 { page.to_owned() } else { format!("{}-{part}.md", page.trim_end_matches(".md")) }
}

fn page_title(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path).trim_end_matches(".md");
    format!("# {name}\n")
}

/// Does a page hold nothing but its identity and its title?
fn is_blank(path: &str, text: &str) -> bool {
    let body = text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")).map_or(text, |(_, body)| body);
    body.trim() == page_title(path).trim()
}

fn journal_row(
    entry: &MemoryEntry,
    state: &str,
    page: Option<&MemoryDocumentRecord>,
    reason: Option<String>,
) -> MemoryDocumentMigrationUpdate {
    MemoryDocumentMigrationUpdate {
        entry_id: entry.entry_id,
        agent_id: entry.agent_id,
        state: state.to_owned(),
        document_id: page.map(|record| record.document_id),
        path: page.map(|record| record.path.clone()),
        digest: page.map(|record| record.digest.clone()),
        commit: page.filter(|_| state == "migrated").map(|record| record.head_commit.clone()),
        reason,
    }
}

impl MemoryDocumentStore {
    /// Bring every page in line with the ledger. One failing page is journaled
    /// with its reason and does not hold the others back.
    pub fn write_pages(&self, agent_id: EntityId, branch_id: EntityId) -> Result<PageOutcome> {
        self.write_due_pages(agent_id, branch_id, None)
    }

    /// The same pass for the resident worker: a failed note waits first.
    pub(crate) fn write_due_pages(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        due_at_ms: Option<i64>,
    ) -> Result<PageOutcome> {
        let mut outcome = PageOutcome::default();
        let mut pages: BTreeMap<String, PageWork> = BTreeMap::new();
        let mut placed: HashMap<EntityId, String> = HashMap::new();
        let due = self.store.entries_off_their_page(agent_id, due_at_ms, 4096)?;
        let places = self.places_of_old_notes(agent_id, &due)?;
        for mut entry in due {
            let held = self.page_of(entry.entry_id)?.filter(|record| !record.retired);
            let own_file = held.as_ref().filter(|record| record.path.starts_with(ENTRY_FILE_PREFIX));
            // The subject rewrote it there: that text moves, not the first one,
            // and it stays when the note itself is replaced or forgotten.
            let mut rewritten = false;
            let edited = own_file.filter(|record| record.revision > 1);
            let read = match edited.map(|record| self.read_current(agent_id, &record.path)).transpose() {
                Ok(read) => read.flatten(),
                Err(error) => {
                    // Its own trouble: the other notes still move.
                    let reason = format!("{error:#}");
                    tracing::warn!(entry = %entry.entry_id, reason, "an edited note can't be read and stays where it is");
                    self.journal(&entry, "failed", held.as_ref(), Some(reason))?;
                    outcome.failed += 1;
                    continue;
                }
            };
            if let Some(read) = read {
                let text = String::from_utf8_lossy(&read.body).into_owned();
                entry.content = text
                    .strip_prefix("---\n")
                    .and_then(|rest| rest.split_once("\n---\n"))
                    .map_or(text.clone(), |(_, body)| body.trim().to_owned());
                rewritten = true;
            }
            if !rewritten && (entry.deleted || entry.superseded_by.is_some()) {
                let page = match (&held, own_file) {
                    (_, Some(_)) => String::new(),
                    (Some(record), None) => home(&places, entry.entry_id, Some(&record.path)).unwrap_or(&record.path).clone(),
                    // A pass that stopped before its journal may have written it.
                    (None, None) => match home(&places, entry.entry_id, None) {
                        Some(page) => page.clone(),
                        None => self.page_for(&entry, &placed, &places)?,
                    },
                };
                let work = pages.entry(page).or_default();
                work.copies.extend(places.get(&entry.entry_id).into_iter().flatten().cloned());
                work.files.extend(own_file.map(|record| record.path.clone()));
                work.remove.push(entry);
                continue;
            }
            if let (Some(record), None) = (&held, own_file) {
                // The subject already moved its text to a page of its choice.
                self.journal(&entry, "migrated", Some(record), None)?;
                continue;
            }
            let page = self.page_for(&entry, &placed, &places)?;
            placed.insert(entry.entry_id, page.clone());
            let work = pages.entry(page).or_default();
            work.files.extend(own_file.map(|record| record.path.clone()));
            work.add.push(entry);
        }
        for (page, work) in pages {
            match self.write_page(agent_id, branch_id, &page, &work) {
                Ok(()) => {
                    outcome.written += work.add.len();
                    outcome.removed += work.remove.len();
                }
                Err(error) => {
                    let reason = format!("{error:#}");
                    tracing::warn!(page, reason, "a memory page could not be written");
                    let mut rows = Vec::with_capacity(work.add.len() + work.remove.len());
                    for entry in work.add.iter().chain(&work.remove) {
                        let held = self.page_of(entry.entry_id)?;
                        rows.push(journal_row(entry, "failed", held.as_ref(), Some(reason.clone())));
                    }
                    self.store.record_memory_document_migrations(&rows)?;
                    outcome.failed += work.add.len() + work.remove.len();
                }
            }
        }
        self.drop_entry_files(agent_id)?;
        Ok(outcome)
    }

    /// The document the journal says holds this entry.
    fn page_of(&self, entry_id: EntityId) -> Result<Option<MemoryDocumentRecord>> {
        let document = self.store.memory_document_migration(entry_id)?.and_then(|journal| journal.document_id);
        Ok(document.map(|id| self.store.memory_document(id)).transpose()?.flatten())
    }

    /// The page an entry goes on: the one the subject named, the page of the
    /// note it replaces, or the page of its day.
    fn page_for(
        &self,
        entry: &MemoryEntry,
        placed: &HashMap<EntityId, String>,
        places: &HashMap<EntityId, Vec<String>>,
    ) -> Result<String> {
        // Before pages, the same column named a generated file.
        if let Some(page) = entry.git_path.as_deref().and_then(shenko_store::memory_page_path) {
            return Ok(page);
        }
        let mut earlier = entry.supersedes;
        let mut seen = 0usize;
        while let Some(id) = earlier.filter(|_| seen < 64) {
            if let Some(page) = placed.get(&id) {
                return Ok(page.clone());
            }
            let held = self.page_of(id)?;
            if let Some(page) = home(places, id, held.as_ref().map(|record| record.path.as_str())) {
                return Ok(page.clone());
            }
            if let Some(record) = held
                && !record.retired
                && !record.path.starts_with(ENTRY_FILE_PREFIX)
            {
                return Ok(record.path);
            }
            let Some(before) = self.store.memory_entry(id)? else { break };
            // Replaced before it was ever written: the page it asked for.
            if let Some(page) = before.git_path.as_deref().and_then(shenko_store::memory_page_path) {
                return Ok(page);
            }
            earlier = before.supersedes;
            seen += 1;
        }
        Ok(day_page(entry))
    }

    /// The pages that hold the notes that `due` replaces or removes. The subject
    /// may have moved or copied them since. A page that can't be read is left
    /// out: it must not hold the others back.
    fn places_of_old_notes(&self, agent_id: EntityId, due: &[MemoryEntry]) -> Result<HashMap<EntityId, Vec<String>>> {
        let mut old = Vec::new();
        for entry in due {
            if entry.deleted || entry.superseded_by.is_some() {
                old.push(entry.clone());
            } else if let Some(id) = entry.supersedes {
                old.extend(self.store.memory_entry(id)?);
            }
        }
        let mut places: HashMap<EntityId, Vec<String>> = HashMap::new();
        if old.is_empty() {
            return Ok(places);
        }
        old.sort_by_key(|entry| entry.entry_id);
        old.dedup_by_key(|entry| entry.entry_id);
        for record in self.store.memory_documents(agent_id, false)? {
            if record.path.starts_with(ENTRY_FILE_PREFIX) {
                continue;
            }
            let text = match self.page_text(agent_id, &record.path) {
                Ok(text) => text.unwrap_or_default(),
                Err(error) => {
                    tracing::warn!(page = %record.path, %error, "a memory page can't be read and keeps what it holds");
                    continue;
                }
            };
            for entry in old.iter().filter(|entry| find_note(&text, entry).is_some()) {
                places.entry(entry.entry_id).or_default().push(record.path.clone());
            }
        }
        Ok(places)
    }

    fn page_text(&self, agent_id: EntityId, path: &str) -> Result<Option<String>> {
        self.read_current(agent_id, path)?.map(|read| Ok(String::from_utf8(read.body)?)).transpose()
    }

    fn write_page(&self, agent_id: EntityId, branch_id: EntityId, page: &str, work: &PageWork) -> Result<()> {
        // The texts this pass changes, by path, and where each note ended up.
        let mut texts: BTreeMap<String, String> = BTreeMap::new();
        let mut before: BTreeMap<String, String> = BTreeMap::new();
        let mut homes: Vec<String> = Vec::with_capacity(work.add.len());
        let mut part = 1usize;
        if !page.is_empty() {
            while let Some(text) = self.page_text(agent_id, &part_path(page, part))? {
                before.insert(part_path(page, part), text);
                part += 1;
            }
            part = part.saturating_sub(1).max(1);
            texts.clone_from(&before);
        }
        for entry in &work.add {
            let written = marker(entry.entry_id);
            if let Some((path, _)) = texts.iter().find(|(_, text)| text.contains(&written)) {
                // An earlier pass published it and stopped before the journal.
                homes.push(path.clone());
                continue;
            }
            let note = note(entry);
            let replaced = entry.supersedes.map(|id| self.store.memory_entry(id)).transpose()?.flatten();
            if let Some(old) = replaced
                && let Some((path, range)) =
                    texts.iter().find_map(|(path, text)| Some((path.clone(), find_note(text, &old)?)))
                && let Some(text) = texts.get_mut(&path)
            {
                let mut without = text.clone();
                without.replace_range(range.clone(), "");
                if without.len() + note.len() <= PAGE_BYTES || is_blank(&path, &without) {
                    text.replace_range(range, &note);
                    homes.push(path);
                    continue;
                }
                // It outgrew its page and goes where a new note would.
                *text = without;
            }
            let mut path = part_path(page, part);
            while texts.get(&path).is_some_and(|text| text.len() + note.len() > PAGE_BYTES) {
                part += 1;
                path = part_path(page, part);
                // A page before it may be gone while this one still has notes.
                if !texts.contains_key(&path)
                    && let Some(text) = self.page_text(agent_id, &path)?
                {
                    before.insert(path.clone(), text.clone());
                    texts.insert(path.clone(), text);
                }
            }
            append(texts.entry(path.clone()).or_insert_with(|| page_title(&path)), &note);
            homes.push(path);
        }
        for path in &work.copies {
            if !texts.contains_key(path)
                && let Some(text) = self.page_text(agent_id, path)?
            {
                before.insert(path.clone(), text.clone());
                texts.insert(path.clone(), text);
            }
        }
        for entry in &work.remove {
            for text in texts.values_mut() {
                while let Some(range) = find_note(text, entry) {
                    text.replace_range(range, "");
                }
            }
        }

        let mut changes: Vec<MemoryDocumentFileChange> = work
            .files
            .iter()
            .map(|path| MemoryDocumentFileChange { path: path.clone(), content: None, retired: false })
            .collect();
        for (path, text) in &texts {
            if before.get(path) == Some(text) {
                continue;
            }
            let content = (!is_blank(path, text)).then(|| text.clone().into_bytes());
            changes.push(MemoryDocumentFileChange { path: path.clone(), content, retired: false });
        }
        if !changes.is_empty() {
            self.publish_pages(agent_id, branch_id, page, work, changes)?;
        }
        // One transaction for the page: every commit waits for the disk and
        // makes a step that is being committed look again.
        let mut rows = Vec::with_capacity(work.add.len() + work.remove.len());
        for (entry, path) in work.add.iter().zip(&homes) {
            let record = self
                .store
                .memory_document_at_path(agent_id, path)?
                .ok_or_else(|| anyhow!("the published page {path} has no document"))?;
            rows.push(journal_row(entry, "migrated", Some(&record), None));
        }
        rows.extend(work.remove.iter().map(|entry| journal_row(entry, "skipped", None, None)));
        self.store.record_memory_document_migrations(&rows)?;
        Ok(())
    }

    fn publish_pages(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        page: &str,
        work: &PageWork,
        changes: Vec<MemoryDocumentFileChange>,
    ) -> Result<()> {
        // A retry of a failed page is a new durable operation, never a replay
        // of the failed one.
        let mut identity = format!("{agent_id}:{page}");
        for (sign, entry) in work.add.iter().map(|entry| ('+', entry)).chain(work.remove.iter().map(|entry| ('-', entry))) {
            let attempts = self.store.memory_document_migration(entry.entry_id)?.map_or(0, |journal| journal.attempts);
            identity.push_str(&format!(":{sign}{}:{}:{attempts}", entry.entry_id, entry.record_revision));
        }
        let operation_id = EntityId::derived("memory-page", identity.as_bytes());
        self.submit(&MemoryDocumentChangeRequest {
            operation_id,
            agent_id,
            branch_id,
            op: MEMORY_DOC_OP_REVISE.to_string(),
            changes,
            expected_head: None,
            summary: format!("notes on {}", if page.is_empty() { "no page" } else { page }),
            sources: work.add.iter().map(|entry| format!("memory-entry:{}", entry.entry_id)).collect(),
            provenance: Some(format!("memory-page:{operation_id}")),
        })?;
        match self.publish(operation_id)? {
            MemoryDocumentPublishOutcome::Committed(_) | MemoryDocumentPublishOutcome::Replayed(_) => Ok(()),
            MemoryDocumentPublishOutcome::Rejected { reason }
            | MemoryDocumentPublishOutcome::Conflicted { reason }
            | MemoryDocumentPublishOutcome::Failed { reason } => Err(anyhow!(reason)),
        }
    }

    fn journal(
        &self,
        entry: &MemoryEntry,
        state: &str,
        page: Option<&MemoryDocumentRecord>,
        reason: Option<String>,
    ) -> Result<()> {
        self.store.record_memory_document_migrations(&[journal_row(entry, state, page, reason)])?;
        Ok(())
    }

    /// Take the two generated file trees that pages replace out of the
    /// repository. Their bytes stay in its history.
    fn drop_entry_files(&self, agent_id: EntityId) -> Result<()> {
        let root = self.root();
        if !root.join("knowledge").exists() && !root.join("legacy").exists() {
            return Ok(());
        }
        let live: std::collections::HashSet<String> =
            self.list(agent_id, false)?.into_iter().map(|record| record.path).collect();
        self.knowledge.drop_generated(&["knowledge", "legacy/entries"], |path| live.contains(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_found_only_while_it_is_as_written() {
        let mut old = MemoryEntry::new(EntityId::new(), "小明喜欢猫");
        old.applicability = Some("平时".into());
        let other = MemoryEntry::new(EntityId::new(), "别的事");
        let mut text = page_title("people/小明.md");
        append(&mut text, &note(&old));
        append(&mut text, &note(&other));
        let range = find_note(&text, &old).unwrap();
        assert!(text[range.clone()].starts_with("## ") && text[range.clone()].contains("适用：平时"));
        let mut without = text.clone();
        without.replace_range(range, "");
        assert!(!without.contains("小明喜欢猫") && find_note(&without, &other).is_some());
        assert!(find_note(&text.replace("喜欢猫", "喜欢狗"), &old).is_none(), "rewritten text belongs to the subject");
        assert!(find_note(&text.replace("## 20", "## 小明 20"), &old).is_none(), "so does a rewritten heading");
        let copied = format!("{}\n{text}", text.replace("喜欢猫", "喜欢狗"));
        let range = find_note(&copied, &old).expect("a rewritten copy does not hide the plain one");
        assert!(range.start > text.len() && copied[range].contains("喜欢猫"));
        assert_eq!(part_path("people/小明.md", 2), "people/小明-2.md");
        assert!(is_blank("a/b.md", "---\ndocument_id: x\n---\n\n# b\n\n"));
    }
}
