//! Finding a passage in the subject's memory.
//!
//! What is searched is the current pages, cut at their headings, and the notes
//! that are not on a page yet. The index lives in memory only. It is built from
//! the committed pages on the first search, and a page is read again when its
//! digest changes, so it can neither go stale nor need a repair.
use std::collections::{HashMap, HashSet};

use shenko_types::{error::ShenkoError, ids::EntityId, object::Digest};

use crate::{MemoryEntry, MemoryQueryFilter, Store};

/// A longer passage without a heading of its own is cut at a blank line.
const SECTION_CHARS: usize = 2_000;
/// Distinct word pairs of a query that count; a pasted article has more.
const QUERY_GRAMS: usize = 256;
/// A word in the page name or the heading says more than one in the text.
const NAME_WEIGHT: f32 = 2.0;

/// One passage of a page, or a note that has no page yet.
#[derive(Debug, Clone, PartialEq)]
pub struct MemorySection {
    /// Path below `/memory`. `None` while the note waits for its page.
    pub page: Option<String>,
    /// The heading above the passage, or the page title. Empty for a note.
    pub heading: String,
    pub text: String,
    /// The note this passage was written as.
    pub entry_id: Option<EntityId>,
}

/// A passage that was found, best first.
#[derive(Debug, Clone, PartialEq)]
pub struct MemorySectionHit {
    pub section: MemorySection,
    /// About 1 for one word in common that no other passage has.
    pub score: f32,
    /// The words of the query that are in it, the rarest first.
    pub matched: Vec<String>,
}

struct Indexed {
    section: MemorySection,
    /// Weighted count of every word and word pair, sorted by word.
    grams: Vec<(u32, f32)>,
    length: f32,
}

#[derive(Default)]
struct AgentSections {
    /// Page path and digest, with its passages.
    pages: HashMap<EntityId, (String, String, Vec<Indexed>)>,
    /// Notes that are not on a page yet.
    waiting: HashMap<EntityId, Indexed>,
}

#[derive(Default)]
pub(crate) struct SectionIndex {
    agents: HashMap<EntityId, AgentSections>,
}

fn is_cjk(c: char) -> bool {
    matches!(c, '\u{3040}'..='\u{30ff}' | '\u{3400}'..='\u{9fff}' | '\u{ac00}'..='\u{d7af}' | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{3ffff}')
}

/// Calls `found` with every word: a Latin word or number as a whole, a run of
/// Chinese as its pairs of characters. `single` adds the characters one by one,
/// for a query of one character.
fn words(text: &str, single: bool, mut found: impl FnMut(&str, bool)) {
    let lower = text.to_lowercase();
    let mut run: Option<(usize, bool)> = None;
    let mut close = |start: usize, end: usize, cjk: bool| {
        let word = &lower[start..end];
        if !cjk {
            return found(word, true);
        }
        let ends: Vec<usize> = word.char_indices().map(|(at, c)| at + c.len_utf8()).collect();
        let mut from = 0;
        for (index, end) in ends.iter().enumerate() {
            if let Some(next) = ends.get(index + 1) {
                found(&word[from..*next], true);
            }
            if single || ends.len() == 1 {
                found(&word[from..*end], ends.len() == 1);
            }
            from = *end;
        }
    };
    for (at, c) in lower.char_indices() {
        let kind = if is_cjk(c) { Some(true) } else if c.is_alphanumeric() || c == '_' { Some(false) } else { None };
        if let Some((start, cjk)) = run
            && kind != Some(cjk)
        {
            close(start, at, cjk);
            run = None;
        }
        if let (None, Some(cjk)) = (run, kind) {
            run = Some((at, cjk));
        }
    }
    if let Some((start, cjk)) = run {
        close(start, lower.len(), cjk);
    }
}

fn gram(word: &str) -> u32 {
    // FNV-1a. Two words that share a number only cost a wrong rank.
    word.bytes().fold(0x811c_9dc5, |hash, byte| (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193))
}

/// Where `word`, given in lower case, first is in `text`, in characters.
/// Lower case can have more characters than the text itself.
pub fn find_word(text: &str, word: &str) -> Option<std::ops::Range<usize>> {
    let last = word.len().checked_sub(1)?;
    let mut lower = String::with_capacity(text.len());
    let mut from = Vec::with_capacity(text.len());
    for (index, c) in text.chars().enumerate() {
        lower.extend(c.to_lowercase());
        from.resize(lower.len(), index);
    }
    let at = lower.find(word)?;
    Some(from[at]..from[at + last] + 1)
}

impl Indexed {
    fn new(section: MemorySection) -> Self {
        let mut counts: HashMap<u32, f32> = HashMap::new();
        let mut length = 0.0;
        let page = section.page.as_deref().unwrap_or_default().trim_end_matches(".md");
        for (text, weight) in [(page, NAME_WEIGHT), (section.heading.as_str(), NAME_WEIGHT), (section.text.as_str(), 1.0)] {
            words(text, true, |word, counted| {
                *counts.entry(gram(word)).or_default() += weight;
                length += f32::from(u8::from(counted));
            });
        }
        let mut grams: Vec<(u32, f32)> = counts.into_iter().collect();
        grams.sort_unstable_by_key(|(gram, _)| *gram);
        Self { section, grams, length }
    }

    fn count(&self, gram: u32) -> f32 {
        self.grams.binary_search_by_key(&gram, |(gram, _)| *gram).map_or(0.0, |at| self.grams[at].1)
    }

    fn holds(&self, phrase: &str) -> bool {
        self.section.text.to_lowercase().contains(phrase) || self.section.heading.to_lowercase().contains(phrase)
    }
}

/// The note id that a heading carries out of sight.
fn heading_entry(line: &str) -> Option<EntityId> {
    line.rsplit_once("<!-- ")?.1.strip_suffix(" -->")?.parse().ok()
}

/// Cut a page at its first and second level headings. `note` gives the words of
/// a note, so a heading inside them still belongs to the note.
fn split_page(path: &str, text: &str, note: impl Fn(EntityId) -> Option<String>) -> Vec<MemorySection> {
    let body = text.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")).map_or(text, |(_, body)| body);
    let mut sections = Vec::new();
    // The last field: a heading that is itself the words of a note.
    let mut heading = (String::new(), None, false);
    let mut passage = String::new();
    let mut fenced = false;
    let (mut at, mut note_end) = (0, 0);
    let mut close = |heading: &(String, Option<EntityId>, bool), passage: &mut String| {
        let text = passage.trim();
        let text = if text.is_empty() && heading.2 { heading.0.as_str() } else { text };
        if !text.is_empty() {
            sections.push(MemorySection {
                page: Some(path.to_owned()),
                heading: heading.0.clone(),
                text: text.to_owned(),
                entry_id: heading.1,
            });
        }
        passage.clear();
    };
    for line in body.split_inclusive('\n') {
        let start = at;
        at += line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        fenced ^= line.trim_start().starts_with("```");
        let title = line.strip_prefix("## ").or_else(|| line.strip_prefix("# ")).filter(|_| !fenced);
        if let Some(title) = title {
            close(&heading, &mut passage);
            let words = heading_entry(line).and_then(|id| Some((id, note(id)?)));
            let mut entry = words.as_ref().map(|(id, _)| *id);
            let of_note = start < note_end;
            if of_note {
                entry = entry.or(heading.1);
            } else if let Some((_, words)) = words {
                let rest = &body[at..];
                let inside = rest.trim_start();
                note_end = if inside.starts_with(words.trim()) { at + rest.len() - inside.len() + words.trim().len() } else { 0 };
            }
            heading = (title.split("<!--").next().unwrap_or(title).trim().to_owned(), entry, of_note);
            continue;
        }
        if line.trim().is_empty() && passage.chars().count() > SECTION_CHARS {
            close(&heading, &mut passage);
        }
        passage.push_str(line);
        passage.push('\n');
    }
    close(&heading, &mut passage);
    sections
}

/// The phrases a query puts in quotes, in lower case.
fn quoted(query: &str) -> Vec<String> {
    let mut phrases = Vec::new();
    for (open, close) in [('「', '」'), ('『', '』'), ('“', '”'), ('"', '"')] {
        let mut rest = query;
        while let Some((_, tail)) = rest.split_once(open)
            && let Some((phrase, after)) = tail.split_once(close)
        {
            if (2..=32).contains(&phrase.trim().chars().count()) {
                phrases.push(phrase.trim().to_lowercase());
            }
            rest = after;
        }
    }
    phrases
}

fn rank(sections: &[&Indexed], query: &str) -> Vec<(f32, usize, Vec<String>)> {
    let mut asked: Vec<(String, u32)> = Vec::new();
    let mut seen = HashSet::new();
    words(query, false, |word, _| {
        let gram = gram(word);
        if asked.len() < QUERY_GRAMS && seen.insert(gram) {
            asked.push((word.to_owned(), gram));
        }
    });
    let phrases = quoted(query);
    let literal = !phrases.is_empty() && sections.iter().any(|one| phrases.iter().all(|phrase| one.holds(phrase)));

    let total = sections.len() as f32;
    let average = sections.iter().map(|one| one.length).sum::<f32>() / total.max(1.0);
    let mut scores = vec![(0.0_f32, Vec::new()); sections.len()];
    let mut weights = Vec::with_capacity(asked.len());
    for (which, (_, gram)) in asked.iter().enumerate() {
        let counts: Vec<f32> = sections.iter().map(|one| one.count(*gram)).collect();
        let having = counts.iter().filter(|count| **count > 0.0).count() as f32;
        // BM25, with a word that is everywhere counting for almost nothing.
        let rarity = ((total - having + 0.5) / (having + 0.5) + 1.0).ln() / (total + 1.0).ln();
        weights.push(rarity);
        for ((count, one), score) in counts.iter().zip(sections).zip(&mut scores) {
            if *count > 0.0 {
                let room = 1.2 * (0.25 + 0.75 * one.length / average.max(1.0));
                score.0 += rarity * count * 2.2 / (count + room);
                score.1.push(which);
            }
        }
    }
    let mut ranked: Vec<(f32, usize, Vec<String>)> = scores
        .into_iter()
        .enumerate()
        .filter(|(at, (score, _))| *score > 0.0 && (!literal || phrases.iter().all(|phrase| sections[*at].holds(phrase))))
        .map(|(at, (score, mut matched))| {
            matched.sort_by(|a, b| weights[*b].total_cmp(&weights[*a]));
            (score, at, matched.into_iter().map(|which| asked[which].0.clone()).collect())
        })
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(b.1.cmp(&a.1)));
    ranked
}

impl Store {
    /// The passages of a subject's memory that fit `query` best. The filter
    /// applies before the limit; a passage that is no note has no kind and no
    /// scope, so it is left out when one is asked for. `include_retired` adds
    /// the notes that were replaced or forgotten.
    pub fn search_memory_sections(
        &self,
        agent_id: EntityId,
        query: &str,
        filter: &MemoryQueryFilter<'_>,
        limit: usize,
    ) -> Result<Vec<MemorySectionHit>, ShenkoError> {
        let mut index = self.section_index.lock();
        let hidden = self.refresh_sections(index.agents.entry(agent_id).or_default(), agent_id)?;
        let known = index.agents.entry(agent_id).or_default();
        let retired: Vec<Indexed> = if filter.include_retired {
            self.query_memory(None, &MemoryQueryFilter { agent_id: Some(agent_id), ..*filter }, i64::MAX as usize)?
                .iter()
                .filter(|entry| entry.deleted || entry.superseded_by.is_some())
                .map(note_section)
                .collect()
        } else {
            Vec::new()
        };
        let mut sections: Vec<&Indexed> = known.pages.values().flat_map(|(_, _, sections)| sections).collect();
        sections.retain(|one| one.section.entry_id.is_none_or(|id| !hidden.contains(&id)));
        sections.extend(known.waiting.values());
        sections.extend(&retired);

        // Before the ranking: what is left out must not decide how it is done.
        if !filter.knowledge_kinds.is_empty() || !filter.scopes.is_empty() {
            let wanted: HashSet<EntityId> = self
                .query_memory(None, &MemoryQueryFilter { agent_id: Some(agent_id), ..*filter }, i64::MAX as usize)?
                .into_iter()
                .map(|entry| entry.entry_id)
                .collect();
            sections.retain(|one| one.section.entry_id.is_some_and(|id| wanted.contains(&id)));
        }
        Ok(rank(&sections, query)
            .into_iter()
            .take(limit)
            .map(|(score, at, matched)| MemorySectionHit { section: sections[at].section.clone(), score, matched })
            .collect())
    }

    /// Bring the index in line with the ledger. Returns the notes that a page
    /// still shows although they were replaced or forgotten since.
    fn refresh_sections(&self, known: &mut AgentSections, agent_id: EntityId) -> Result<HashSet<EntityId>, ShenkoError> {
        let documents = self.memory_documents(agent_id, false)?;
        let current: HashSet<EntityId> = documents.iter().map(|document| document.document_id).collect();
        known.pages.retain(|id, _| current.contains(id));
        let mut on_pages: HashSet<EntityId> = HashSet::new();
        for document in documents {
            // A file of one note that was never edited says what the note says.
            let old_note = document.path.strip_prefix(crate::ENTRY_FILE_PREFIX)
                .and_then(|name| name.strip_suffix(".md")?.parse::<EntityId>().ok());
            if let Some(id) = old_note {
                if document.revision == 1 {
                    known.pages.remove(&document.document_id);
                    continue;
                }
                on_pages.insert(id);
            }
            if known.pages.get(&document.document_id)
                .is_some_and(|(path, digest, _)| *path == document.path && *digest == document.digest)
            {
                continue;
            }
            // One page that can't be read must not take the others with it.
            let bytes = match self.cas.read_object(&Digest(document.digest.clone())) {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(page = %document.path, %error, "a memory page is missing from the search");
                    known.pages.remove(&document.document_id);
                    continue;
                }
            };
            // A heading can be edited: only a note of this subject counts.
            let note = |id| self.memory_entry(id).ok().flatten()
                .filter(|entry| entry.agent_id == agent_id).map(|entry| entry.content);
            let sections =
                split_page(&document.path, &String::from_utf8_lossy(&bytes), note).into_iter().map(Indexed::new).collect();
            known.pages.insert(document.document_id, (document.path, document.digest, sections));
        }
        // A page can be out before its journal says so: the note is shown once.
        on_pages.extend(known.pages.values().flat_map(|(_, _, sections)| sections).filter_map(|one| one.section.entry_id));
        let mut hidden = HashSet::new();
        let mut waiting = HashSet::new();
        for entry in self.entries_off_their_page(agent_id, None, usize::MAX)? {
            if entry.deleted || entry.superseded_by.is_some() {
                hidden.insert(entry.entry_id);
            } else if !on_pages.contains(&entry.entry_id) {
                waiting.insert(entry.entry_id);
                known.waiting.entry(entry.entry_id).or_insert_with(|| note_section(&entry));
            }
        }
        known.waiting.retain(|id, _| waiting.contains(id));
        Ok(hidden)
    }
}

/// What a page says of a note under its heading. A source that only names the
/// saving itself is left out.
pub fn note_text(entry: &MemoryEntry) -> String {
    let mut text = entry.content.trim_end().to_owned();
    if let Some(applicability) = entry.applicability.as_deref().filter(|text| !text.trim().is_empty()) {
        text.push_str(&format!("\n\n适用：{applicability}"));
    }
    if let Some(source) = entry.source.as_deref().filter(|text| !text.starts_with("subject-intent:") && !text.starts_with("memory-intent:")) {
        text.push_str(&format!("\n\n出处：{source}"));
    }
    text
}

fn note_section(entry: &MemoryEntry) -> Indexed {
    Indexed::new(MemorySection {
        page: entry.git_path.clone(),
        heading: String::new(),
        text: note_text(entry),
        entry_id: Some(entry.entry_id),
    })
}

/// Rank candidate `MemoryEntry` rows in memory using the same CJK bigram and
/// case-insensitive Latin word BM25 scoring as `search_memory_sections`,
/// requiring no schema or FTS tokenizer migration.
pub(crate) fn rank_memory_entries(
    entries: Vec<MemoryEntry>,
    query: &str,
    limit: usize,
) -> Vec<MemoryEntry> {
    if entries.is_empty() || limit == 0 {
        return Vec::new();
    }
    let indexed: Vec<Indexed> = entries.iter().map(note_section).collect();
    let refs: Vec<&Indexed> = indexed.iter().collect();
    let mut ranked = rank(&refs, query);
    // Candidates arrive newest-first; break exact BM25 score ties deterministically
    // in favor of the newer entry (smaller index).
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked
        .into_iter()
        .take(limit)
        .map(|(_, at, _)| entries[at].clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_is_cut_at_its_headings_and_searched_by_word_pairs() {
        let id = EntityId::new();
        let page = format!(
            "---\ndocument_id: x\n---\n\n# 小明\n\n第一次见面在群里。\n\n## 2026-12-30 10:00 <!-- {id} -->\n\n他养了一只橘猫，叫年糕。\n\n```\n# 不是标题\n```\n\n## 工作\n\n在做 shenko 的浏览器插件。\n"
        );
        let sections = split_page("people/小明.md", &page, |_| Some("他养了一只橘猫，叫年糕。".into()));
        assert_eq!(sections.iter().map(|one| one.heading.as_str()).collect::<Vec<_>>(), ["小明", "2026-12-30 10:00", "工作"]);
        assert_eq!(sections[1].entry_id, Some(id));
        assert!(sections[1].text.contains("# 不是标题"));

        // An id that is no note of this subject says nothing.
        assert_eq!(split_page("people/小明.md", &page, |_| None)[1].entry_id, None);

        // A heading inside the note is the note's; one after it is the page's.
        let page = format!("## 2026-12-30 10:00 <!-- {id} -->\n\n# 计划\n\n去海边。\n\n## 后来\n\n下雨了。\n");
        let owners = split_page("a.md", &page, |_| Some("# 计划\n\n去海边。".into()));
        assert_eq!(owners.iter().map(|one| one.entry_id).collect::<Vec<_>>(), [Some(id), None]);

        // A note that is nothing but a heading is still found.
        let page = format!("# a\n\n## 2026-12-30 10:00 <!-- {id} -->\n\n# 花生过敏\n\n## 空的\n");
        let only = split_page("a.md", &page, |_| Some("# 花生过敏".into()));
        assert_eq!(only.iter().map(|one| (one.text.as_str(), one.entry_id)).collect::<Vec<_>>(), [("花生过敏", Some(id))]);

        let indexed: Vec<Indexed> = sections.into_iter().map(Indexed::new).collect();
        let all: Vec<&Indexed> = indexed.iter().collect();
        let best = |query: &str| rank(&all, query).first().map(|(_, at, matched)| (*at, matched[0].clone()));
        assert_eq!(best("他家那只橘猫叫什么来着").map(|(at, _)| at), Some(1));
        assert_eq!(best("猫"), Some((1, "猫".into())));
        assert_eq!(best("SHENKO 插件").map(|(at, _)| at), Some(2));
        assert_eq!(best("量子纠缠"), None);
        // Quotes ask for these exact words, when something has them.
        assert_eq!(rank(&all, "小明说的「橘猫，叫年糕」").len(), 1);
        assert!(rank(&all, "小明说的「没人说过」").len() > 1);
    }
}
