//! Project only published versions. No filesystem paths or candidate bytes are opened by the UI.
use anyhow::{Context, Result, ensure};
use shenko_memory::MemoryDocumentStore;
use shenko_store::{
    MemoryDocumentIntentRecord, MemoryDocumentRecord, MemoryDocumentRevisionRecord, MemoryQueryFilter, Store,
};
use shenko_types::{ids::EntityId, object::Digest};
use shenko_ui::config_service::{
    CognitiveDocumentViewProvider, DocumentBody, DocumentEntry, DocumentKey, DocumentRevisions, DocumentSearch,
    DocumentTree, DocumentVersion, MatchExcerpt,
};
use std::{collections::HashMap, sync::Arc};

pub(crate) struct StoreGitCognitiveDocumentViewProvider {
    pub documents: Arc<MemoryDocumentStore>,
    pub store: Arc<Store>,
}

impl StoreGitCognitiveDocumentViewProvider {
    fn text(&self, page: &MemoryDocumentRecord) -> Result<String> {
        let bytes = self.store.cas.read_object(&Digest(page.digest.clone()))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn owned(&self, agent: EntityId, id: EntityId) -> Result<bool> {
        Ok(self
            .store
            .memory_document(id)?
            .is_some_and(|d| d.agent_id == agent))
    }

    fn version_with_cache(
        &self,
        agent: EntityId,
        row: MemoryDocumentRevisionRecord,
        intents: &mut HashMap<EntityId, MemoryDocumentIntentRecord>,
    ) -> Result<DocumentVersion> {
        let intent = match intents.entry(row.operation_id) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(slot) => {
                let loaded = self
                    .store
                    .memory_document_intent(row.operation_id)?
                    .context("missing document operation")?;
                slot.insert(loaded)
            }
        };
        ensure!(
            intent.agent_id == agent,
            "document operation belongs to another subject"
        );
        let id = row.document_id.to_string();
        let publication = intent
            .receipt
            .as_ref()
            .and_then(|receipt| {
                receipt.documents.iter().find(|d| {
                    d.document_id == id
                        && d.revision == row.revision
                        && d.path == row.path
                        && d.digest.as_ref() == Some(&row.digest)
                })
            })
            .context("missing version receipt")?;
        Ok(DocumentVersion {
            document_id: row.document_id,
            path: row.path,
            revision: row.revision,
            git_commit: row.head_commit,
            operation_id: row.operation_id,
            created_at: row.created_at_ms,
            summary: intent.summary.clone(),
            source_refs: intent.sources.clone(),
            provenance: intent.provenance.clone(),
            retired: publication.retired,
        })
    }

    fn version(
        &self,
        agent: EntityId,
        row: MemoryDocumentRevisionRecord,
    ) -> Result<DocumentVersion> {
        let mut intents = HashMap::new();
        self.version_with_cache(agent, row, &mut intents)
    }

    fn entry(&self, record: MemoryDocumentRecord, historical: bool) -> Result<DocumentEntry> {
        let lookup = |revision| {
            self.store
                .memory_document_revision(record.document_id, revision)
        };
        // A deletion advances the current row without appending new bytes. Cite the
        // preceding readable version, preserving retirement on the current projection.
        let row = match lookup(record.revision)? {
            None if record.retired && !historical && record.revision > 1 => {
                lookup(record.revision - 1)?
            }
            other => other,
        }
        .context("missing document version")?;
        ensure!(
            row.digest == record.digest && row.path == record.path,
            "version mismatch"
        );
        let mut version = self.version(record.agent_id, row)?;
        let updated_at = if historical {
            version.created_at
        } else {
            version.retired = record.retired;
            record.updated_at_ms
        };
        let title = version
            .path
            .rsplit("/")
            .next()
            .unwrap_or_default()
            .trim_end_matches(".md")
            .to_owned();
        Ok(DocumentEntry {
            version,
            title,
            updated_at,
            excerpt: None,
        })
    }

    fn body(
        &self,
        agent: EntityId,
        doc: shenko_memory::MemoryDocumentRead,
        historical: bool,
    ) -> Result<DocumentBody> {
        ensure!(doc.record.agent_id == agent, "document identity changed");
        Ok(DocumentBody {
            entry: self.entry(doc.record, historical)?,
            body: String::from_utf8(doc.body)?,
        })
    }
}

impl CognitiveDocumentViewProvider for StoreGitCognitiveDocumentViewProvider {
    fn tree(
        &self,
        agent: EntityId,
        include_retired: bool,
        offset: usize,
        limit: usize,
    ) -> Result<DocumentTree> {
        let state = self.documents.tree_state()?;
        let mut records = self.documents.list(agent, include_retired)?;
        let total = records.len();
        records.sort_by(|a, b| {
            (a.path != "MEMORY.md", &a.path, a.retired, a.document_id).cmp(&(
                b.path != "MEMORY.md",
                &b.path,
                b.retired,
                b.document_id,
            ))
        });
        let entries: Vec<DocumentEntry> = records
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|r| self.entry(r, false))
            .collect::<Result<_>>()?;
        ensure!(
            state == self.documents.tree_state()?,
            "document tree changed during listing"
        );
        Ok(DocumentTree {
            truncated: offset.saturating_add(entries.len()) < total,
            entries,
            total,
            tree_revision: state.tree_revision,
            head_commit: state.head_commit,
            status: if total == 0 { "empty" } else { "published" }.into(),
        })
    }

    fn read_current(&self, agent: EntityId, key: DocumentKey) -> Result<Option<DocumentBody>> {
        let id = match key {
            DocumentKey::Id(id) => {
                if !self.owned(agent, id)? {
                    return Ok(None);
                }
                id
            }
            DocumentKey::Path(path) => {
                ensure!(
                    shenko_store::is_valid_document_path(&path),
                    "invalid document path"
                );
                let Some(row) = self.store.memory_document_at_path(agent, &path)? else {
                    return Ok(None);
                };
                // A plain filename may itself look like a UUID. Resolve it only as a path.
                let Some(doc) = self
                    .documents
                    .read_current(agent, &row.document_id.to_string())?
                else {
                    return Ok(None);
                };
                if doc.record.path != path || doc.record.retired {
                    return Ok(None);
                }
                return self.body(agent, doc, false).map(Some);
            }
        };
        self.documents
            .read_current(agent, &id.to_string())?
            .map(|doc| self.body(agent, doc, false))
            .transpose()
    }

    fn revisions(
        &self,
        agent: EntityId,
        id: EntityId,
        offset: usize,
        limit: usize,
    ) -> Result<Option<DocumentRevisions>> {
        if !self.owned(agent, id)? {
            return Ok(None);
        }
        let mut rows = self.documents.revisions(id)?;
        let total = rows.len();
        let end = total.saturating_sub(offset);
        let start = end.saturating_sub(limit);
        let truncated = start > 0;
        let slice = rows.drain(start..end);
        let mut intents = HashMap::new();
        let revisions = slice
            .map(|row| self.version_with_cache(agent, row, &mut intents))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(DocumentRevisions {
            revisions,
            total,
            truncated,
        }))
    }

    fn read_revision(
        &self,
        agent: EntityId,
        id: EntityId,
        revision: u64,
    ) -> Result<Option<DocumentBody>> {
        if !self.owned(agent, id)? {
            return Ok(None);
        }
        self.documents
            .read_revision(id, revision)?
            .map(|doc| self.body(agent, doc, true))
            .transpose()
    }

    fn diff(&self, agent: EntityId, id: EntityId, from: u64, to: u64) -> Result<Option<String>> {
        let Some(before) = self.read_revision(agent, id, from)? else {
            return Ok(None);
        };
        let Some(after) = self.read_revision(agent, id, to)? else {
            return Ok(None);
        };
        Ok(Some(line_diff(&before.body, &after.body)))
    }

    fn search(
        &self,
        agent: EntityId,
        query: &str,
        include_retired: bool,
        limit: usize,
    ) -> Result<DocumentSearch> {
        let current = self.store.memory_documents(agent, false)?;
        let filter = MemoryQueryFilter {
            agent_id: Some(agent), knowledge_kinds: &[], scopes: &[], include_retired: false,
        };
        // The best passage of a page stands for the page.
        let mut found: Vec<(&MemoryDocumentRecord, MatchExcerpt)> = Vec::new();
        for hit in self.store.search_memory_sections(agent, query, &filter, usize::MAX)? {
            if found.len() > limit {
                break;
            }
            let Some(page) = current.iter().find(|page| Some(&page.path) == hit.section.page.as_ref()) else { continue };
            if !found.iter().any(|(known, _)| known.document_id == page.document_id) {
                let word = hit.matched.first().map_or("", String::as_str);
                found.push((page, excerpt(&self.text(page)?, &hit.section.text, word)));
            }
        }
        // A withdrawn page is in no index: it is read for the words themselves.
        let withdrawn = if include_retired { self.store.memory_documents(agent, true)? } else { Vec::new() };
        let words = query.trim().to_lowercase();
        for page in withdrawn.iter().filter(|page| page.retired) {
            if found.len() > limit {
                break;
            }
            let text = self.text(page)?;
            if text.to_lowercase().contains(&words) {
                found.push((page, excerpt(&text, &text, &words)));
            }
        }
        let truncated = found.len() > limit;
        let entries = found
            .into_iter()
            .take(limit)
            .map(|(page, excerpt)| {
                let mut entry = self.entry(page.clone(), false)?;
                entry.excerpt = Some(excerpt);
                Ok(entry)
            })
            .collect::<Result<_>>()?;
        Ok(DocumentSearch { entries, truncated })
    }
}

/// 400 characters of a page around `word` in one of its passages.
fn excerpt(text: &str, passage: &str, word: &str) -> MatchExcerpt {
    let start = text.find(passage).unwrap_or(0);
    let lower = text[start..].to_lowercase();
    let word_at = (!word.is_empty()).then(|| lower.find(word)).flatten();
    let at = text[..start].chars().count() + word_at.map_or(0, |byte| lower[..byte].chars().count());
    let start_char = at.saturating_sub(100);
    let mut rest = text.chars().skip(start_char);
    let preview: String = rest.by_ref().take(400).collect();
    MatchExcerpt {
        preview,
        start_char,
        truncated_before: start_char > 0,
        truncated_after: rest.next().is_some(),
        match_visible: word_at.is_some(),
    }
}

/// Stable deletion-first LCS. Bound the matrix even for million-line documents:
/// a large changed middle is one replacement, with common outer lines preserved.
fn line_diff(before: &str, after: &str) -> String {
    fn emit(out: &mut String, prefix: &str, line: &str) {
        out.push_str(prefix);
        out.push_str(line);
        if !line.ends_with("\n") {
            out.push_str("\n\\ No newline at end of file\n");
        }
    }
    if before == after {
        return String::new();
    }
    let a: Vec<_> = before.split_inclusive("\n").collect();
    let b: Vec<_> = after.split_inclusive("\n").collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let suffix = a[prefix..]
        .iter()
        .rev()
        .zip(b[prefix..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut out = String::new();
    for line in &a[..prefix] {
        emit(&mut out, " ", line);
    }
    let (left, right) = (&a[prefix..a.len() - suffix], &b[prefix..b.len() - suffix]);
    let width = right.len() + 1;
    let cells = (left.len() + 1).saturating_mul(width);
    let mut lengths = if cells <= 1_000_000 {
        vec![0u32; cells]
    } else {
        vec![]
    };
    if !lengths.is_empty() {
        for i in (0..left.len()).rev() {
            for j in (0..right.len()).rev() {
                let k = i * width + j;
                lengths[k] = if left[i] == right[j] {
                    1 + lengths[k + width + 1]
                } else {
                    lengths[k + width].max(lengths[k + 1])
                };
            }
        }
    }
    let (mut i, mut j) = (0, 0);
    while i < left.len() || j < right.len() {
        let k = i * width + j;
        if i < left.len() && j < right.len() && left[i] == right[j] {
            emit(&mut out, " ", left[i]);
            i += 1;
            j += 1;
        } else if j == right.len()
            || (i < left.len() && (lengths.is_empty() || lengths[k + width] >= lengths[k + 1]))
        {
            emit(&mut out, "-", left[i]);
            i += 1;
        } else {
            emit(&mut out, "+", right[j]);
            j += 1;
        }
    }
    for line in &a[a.len() - suffix..] {
        emit(&mut out, " ", line);
    }
    out
}

#[cfg(test)]
mod tests;
