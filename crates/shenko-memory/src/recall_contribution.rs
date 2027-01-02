//! Pluggable recent & relevant memory recall contribution plugin on
//! `HookPointId::CONTEXT_COLLECT`.
//!
//! Surfaces a bounded, provenance-bearing index of:
//! 1. Recently committed live `memory_entries` (so a `remember` written minutes
//!    ago does not vanish into a cold warehouse across compactions);
//! 2. Older passages of memory that fit what was just said, found by the same
//!    search as `memory.query` (no hardcoded domain keywords, no
//!    audience/channel/group filter — R104 compliant);
//! 3. A bounded preview of the committed `MEMORY.md` document when present
//!    (document-memory context contract).
//!
//! Strictly K7/K8/K9 compliant:
//! - Registered via Cordis `Plugin` lifecycle onto `HookPointId::CONTEXT_COLLECT`
//!   and withdrawn cleanly on disposal.
//! - Independently configurable, disableable, and replaceable by alternative
//!   recall plugins (e.g. embedding/QMD/OpenViking) without touching the kernel.
//! - Zero lecturing, zero blocking, zero audience ACL, and zero retired/uncommitted
//!   leakage.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use cordis_core::{Context, InjectSpec, Plugin, Service};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
use shenko_context_policy::{bounded_excerpt, estimate_tokens};
use shenko_kernel::hooks::{
    HOOK_SCHEMA_VERSION, HookEntry, HookHandler, HookPayload, HookPointId, HookRegistry,
    HookResult, HookSpec, STANDARD_HOOK_POINT_MAJOR,
};
use shenko_store::{MemoryEntry, MemoryQueryFilter, MemorySectionHit, Store};
use shenko_types::ids::EntityId;
use shenko_types::object::{ArtifactRef, Digest, SchemaRef, VersionRef};
use shenko_types::plugin_runtime::{
    ContextCollectRequest, ContextContribution, ContributionKind, ContributionLifetime,
    ContributionSlot, ContributionSource, EventSender,
};

/// How far down a search passages are looked at. One note can have many.
const LOOKED_AT: usize = 64;

pub const UNIT_ID: &str = "continuity.recent-memory-recall";
pub const CONTRIBUTION_KEY: &str = "memory.recent-recall";

fn plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(
        0x9a42e815_3c7f_4b2d_8e10_6f5d4c3b2a19,
    ))
}

fn hook_id() -> EntityId {
    EntityId::derived("shenko.continuity.recent-memory-recall.hook.v1", b"context.collect")
}

fn default_max_recent_per_page() -> usize {
    2
}

fn default_min_recent_preferences() -> usize {
    2
}

fn default_max_recent_chars() -> usize {
    1200
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryRecallConfig {
    /// Maximum recent live `memory_entries` listed in the recent-memory index.
    pub max_recent_entries: usize,
    /// Maximum recent entries sharing the same topic page or top-level directory
    /// prefix (`0` disables per-page throttling). Prevents bulk writes to one
    /// topic/glossary from crowding out the entire recent window.
    #[serde(default = "default_max_recent_per_page")]
    pub max_recent_per_page: usize,
    /// Reserved floor of recent slots for recent `preference` / `correction` /
    /// superseding entries within `recent_window_hours`.
    #[serde(default = "default_min_recent_preferences")]
    pub min_recent_preferences: usize,
    /// Maximum characters allocated to the `[最近记下来的事]` section so recent
    /// notes cannot starve `PEOPLE` and `RELATED` recall (`0` uses remaining budget).
    #[serde(default = "default_max_recent_chars")]
    pub max_recent_chars: usize,
    /// Age window (hours) for the recent-memory index.
    pub recent_window_hours: u64,
    /// Maximum older passages surfaced because they fit what was said.
    pub max_query_hits: usize,
    /// Maximum speakers for whom the note that is most about them is shown.
    pub max_people: usize,
    /// How well a passage must fit: 1 is one word in common that is in no
    /// other passage, or a few words that are in several.
    pub min_query_score: f64,
    /// Include a bounded preview of the committed `MEMORY.md` document if present.
    pub include_memory_index_doc: bool,
    /// Maximum characters per memory entry snippet.
    pub max_snippet_chars: usize,
    /// Maximum characters for the committed `MEMORY.md` preview.
    pub max_doc_preview_chars: usize,
    /// Maximum total characters across the whole memory recall contribution.
    pub max_total_chars: usize,
}

impl Default for MemoryRecallConfig {
    fn default() -> Self {
        Self {
            max_recent_entries: 8,
            max_recent_per_page: default_max_recent_per_page(),
            min_recent_preferences: default_min_recent_preferences(),
            max_recent_chars: default_max_recent_chars(),
            recent_window_hours: 24,
            max_query_hits: 4,
            max_people: 3,
            min_query_score: 1.0,
            include_memory_index_doc: true,
            max_snippet_chars: 180,
            max_doc_preview_chars: 600,
            max_total_chars: 2800,
        }
    }
}

impl MemoryRecallConfig {
    pub fn default_config() -> Value {
        let d = Self::default();
        serde_json::json!({
            "max_recent_entries": d.max_recent_entries,
            "max_recent_per_page": d.max_recent_per_page,
            "min_recent_preferences": d.min_recent_preferences,
            "max_recent_chars": d.max_recent_chars,
            "recent_window_hours": d.recent_window_hours,
            "max_query_hits": d.max_query_hits,
            "max_people": d.max_people,
            "min_query_score": d.min_query_score,
            "include_memory_index_doc": d.include_memory_index_doc,
            "max_snippet_chars": d.max_snippet_chars,
            "max_doc_preview_chars": d.max_doc_preview_chars,
            "max_total_chars": d.max_total_chars,
        })
    }

    pub fn config_from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "recent-memory-recall configuration must be an object".to_string())?;
        let def = Self::default();
        let usize_field = |key: &str, fallback: usize, max: usize| -> Result<usize, String> {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= max)
                    .ok_or_else(|| format!("recent-memory-recall {key} must be an integer in 0..={max}")),
            }
        };
        let u64_field = |key: &str, fallback: u64, max: u64| -> Result<u64, String> {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .filter(|n| *n <= max)
                    .ok_or_else(|| format!("recent-memory-recall {key} must be an integer in 0..={max}")),
            }
        };
        let bool_field = |key: &str, fallback: bool| -> Result<bool, String> {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_bool()
                    .ok_or_else(|| format!("recent-memory-recall {key} must be a boolean")),
            }
        };
        Ok(Self {
            max_recent_entries: usize_field("max_recent_entries", def.max_recent_entries, 32)?,
            max_recent_per_page: usize_field("max_recent_per_page", def.max_recent_per_page, 32)?,
            min_recent_preferences: usize_field(
                "min_recent_preferences",
                def.min_recent_preferences,
                32,
            )?,
            max_recent_chars: usize_field("max_recent_chars", def.max_recent_chars, 16_384)?,
            recent_window_hours: u64_field("recent_window_hours", def.recent_window_hours, 720)?,
            max_query_hits: usize_field("max_query_hits", def.max_query_hits, 16)?,
            max_people: usize_field("max_people", def.max_people, 16)?,
            min_query_score: match obj.get("min_query_score") {
                None => def.min_query_score,
                Some(v) => v.as_f64().filter(|score| (0.0..=1_000.0).contains(score)).ok_or_else(|| {
                    "recent-memory-recall min_query_score must be a number in 0..=1000".to_string()
                })?,
            },
            include_memory_index_doc: bool_field(
                "include_memory_index_doc",
                def.include_memory_index_doc,
            )?,
            max_snippet_chars: usize_field("max_snippet_chars", def.max_snippet_chars, 1_000)?,
            max_doc_preview_chars: usize_field(
                "max_doc_preview_chars",
                def.max_doc_preview_chars,
                4_096,
            )?,
            max_total_chars: usize_field("max_total_chars", def.max_total_chars, 16_384)?,
        })
    }
}

pub struct MemoryRecallPluginConfig {
    pub store: Arc<Store>,
    pub config: MemoryRecallConfig,
}

struct MemoryRecallHandler {
    store: Arc<Store>,
    config: MemoryRecallConfig,
}

/// Group entries sharing the same topic page, continuation suffix (`foo-2.md`),
/// or top-level directory prefix (`vocab/a.md`, `vocab/b.md` -> `"vocab"`).
/// Default unpaged / daily `journal/` entries are not throttled as one bucket.
fn page_throttle_bucket(git_path: Option<&str>) -> Option<String> {
    let path = git_path?.trim().trim_start_matches('/');
    if path.is_empty() {
        return None;
    }
    let head = path.split('/').next().unwrap_or(path);
    if head.eq_ignore_ascii_case("journal") {
        return None;
    }
    let stem = head.strip_suffix(".md").unwrap_or(head);
    let base = match stem.rsplit_once('-') {
        Some((prefix, suffix))
            if !prefix.is_empty()
                && !suffix.is_empty()
                && suffix.bytes().all(|b| b.is_ascii_digit()) =>
        {
            prefix
        }
        _ => stem,
    };
    (!base.is_empty()).then(|| base.to_lowercase())
}

fn is_preference_or_correction(entry: &MemoryEntry) -> bool {
    entry.kind.eq_ignore_ascii_case("preference")
        || entry.kind.eq_ignore_ascii_case("correction")
        || entry.supersedes.is_some()
}

fn relative_age_label(now_ms: i64, created_at_ms: i64) -> String {
    let mins = now_ms.saturating_sub(created_at_ms).max(0) / 60_000;
    match mins {
        0 => "刚刚".to_string(),
        1..60 => format!("{mins} 分钟前"),
        60..2_880 => format!("约 {} 小时前", mins / 60),
        _ => format!("约 {} 天前", mins / 1_440),
    }
}

fn related_snippet(text: &str, term: &str, limit: usize) -> String {
    let total = text.chars().count();
    if total <= limit || limit == 0 {
        return bounded_excerpt(text, limit);
    }
    // bounded_excerpt 在给定长度之外追加省略号，先为它留一位。
    let Some(std::ops::Range { start, end }) = shenko_store::find_word(text, term) else {
        return bounded_excerpt(text, limit - 1);
    };
    let len = end - start;
    if end < limit {
        return bounded_excerpt(text, limit - 1);
    }
    if len >= limit {
        return text.chars().skip(start).take(limit).collect();
    }

    // 保留可能含有纠正声明的开头，余量分给命中前后。省略号也计入预算。
    let context = limit - len - 1;
    let after = (total - end).min(context.div_ceil(3));
    let head = (context - after) / 2;
    let before = context - after - head;
    let trailing_mark = after > 0 && end + after < total;
    let mut snippet: String = text.chars().take(head).collect();
    snippet.push('…');
    snippet.extend(
        text.chars()
            .skip(start - before)
            .take(before + len + after - usize::from(trailing_mark)),
    );
    if trailing_mark {
        snippet.push('…');
    }
    bounded_excerpt(&snippet, limit)
}

/// Is the whole account in `text`, not as a part of a longer one?
fn holds_account(text: &str, account: &str) -> bool {
    let part = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
    text.match_indices(account)
        .any(|(at, _)| !part(text[..at].chars().next_back()) && !part(text[at + account.len()..].chars().next()))
}

fn format_entry_line(entry: &MemoryEntry, now_ms: i64, snippet: &str) -> String {
    let age = relative_age_label(now_ms, entry.created_at_ms);
    let scope = entry.applicability.as_deref().map(|s| bounded_excerpt(s, 56));
    let source = entry.source.as_deref().map(|s| bounded_excerpt(s, 64));
    let mut line = format!("- [entry {} · {} · 记录于{}] {}", entry.entry_id, entry.kind, age, snippet);
    if let Some(scope) = scope { line.push_str(&format!(" [适用 {scope:?}]")); }
    if let Some(source) = source { line.push_str(&format!(" [出处 {source:?}]")); }
    line
}

impl MemoryRecallHandler {
    fn source(&self) -> ContributionSource {
        ContributionSource {
            plugin_id: plugin_id(),
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            artifact_digest: None,
            kind: ContributionKind::Reminder,
        }
    }

    /// The note that is most about a sender: one that has the account or a
    /// name in its heading or first line, before one that only mentions it.
    /// `sure` is false when the account could be somebody else's as well.
    fn about(&self, agent_id: EntityId, sender: &EventSender, said: &str, sure: bool) -> anyhow::Result<Option<(MemorySectionHit, bool)>> {
        let names: Vec<String> =
            sender.names.iter().filter(|name| name.chars().count() > 1).map(|name| name.to_lowercase()).collect();
        let account = sender.account.to_lowercase();
        let filter = MemoryQueryFilter { agent_id: Some(agent_id), knowledge_kinds: &[], scopes: &[], include_retired: false };
        // What they quote must not become the exact words to look for.
        let query = format!("{account} {} {said}", names.join(" ")).replace(['「', '『', '“', '"'], " ");
        let has_account = |text: &str| sure && account.len() > 4 && holds_account(text, &account);
        let named = |text: &str| has_account(text) || names.iter().any(|name| text.contains(name));
        let mut mentioned = None;
        for hit in self.store.search_memory_sections(agent_id, &query, &filter, LOOKED_AT)? {
            let text = hit.section.text.to_lowercase();
            let page = hit.section.page.as_deref().unwrap_or_default();
            let head = format!("{page}\n{}\n{}", hit.section.heading, text.lines().next().unwrap_or_default()).to_lowercase();
            let by_account = has_account(&head) || has_account(&text);
            if named(&head) {
                return Ok(Some((hit, by_account)));
            }
            if mentioned.is_none() && named(&text) {
                mentioned = Some((hit, by_account));
            }
        }
        Ok(mentioned)
    }

    /// One line for a passage, around the first of `words` that is in it.
    /// Format one passage around the first of `words` that is in it, returning
    /// its optional backing `entry_id` alongside the rendered line so callers
    /// can deduplicate strictly against actually-emitted entries.
    fn format_hit_line(
        &self,
        hit: &MemorySectionHit,
        words: &[String],
        now_ms: i64,
    ) -> anyhow::Result<Option<(Option<EntityId>, String)>> {
        let word = words.first().map_or(String::new(), |word| word.to_lowercase());
        let snippet = related_snippet(&hit.section.text, &word, self.config.max_snippet_chars);
        Ok(match hit.section.entry_id {
            Some(id) => self
                .store
                .memory_entry(id)?
                .map(|entry| (Some(id), format_entry_line(&entry, now_ms, &snippet))),
            None => Some((
                None,
                format!(
                    "- [{} · {}] {snippet}",
                    hit.section.page.as_deref().unwrap_or_default(),
                    hit.section.heading
                ),
            )),
        })
    }

    fn build_recall_text(
        &self,
        request: &ContextCollectRequest,
        now_ms: i64,
    ) -> anyhow::Result<Option<String>> {
        if self.config.max_total_chars < 120 {
            return Ok(None);
        }
        let filter = MemoryQueryFilter {
            agent_id: Some(request.agent_id),
            knowledge_kinds: &[],
            scopes: &[],
            include_retired: false,
        };

        // 1. Recent live committed entries (within configured age window):
        //    - reserve a floor for recent `preference` / `correction` / superseding
        //      entries so bulk writes cannot crowd them out;
        //    - throttle entries sharing the same page or top-level directory prefix.
        //    Deduplication here is local to the recent list; entries dropped later
        //    by `max_recent_chars` remain eligible for PEOPLE and RELATED.
        let cutoff_ms = now_ms.saturating_sub(
            i64::try_from(self.config.recent_window_hours.saturating_mul(3_600_000))
                .unwrap_or(i64::MAX),
        );
        let mut recent = Vec::new();
        let mut recent_ids = BTreeSet::new();
        if self.config.max_recent_entries > 0 {
            let scan_limit = self.config.max_recent_entries.saturating_mul(16).max(128);
            let candidates: Vec<MemoryEntry> = self
                .store
                .query_memory(None, &filter, scan_limit)?
                .into_iter()
                .filter(|entry| entry.created_at_ms >= cutoff_ms)
                .collect();

            let mut page_counts: HashMap<String, usize> = HashMap::new();
            let reserved_target = self
                .config
                .min_recent_preferences
                .min(self.config.max_recent_entries);
            if reserved_target > 0 {
                let pref_kinds = ["preference".to_string(), "correction".to_string()];
                let pref_filter = MemoryQueryFilter {
                    agent_id: Some(request.agent_id),
                    knowledge_kinds: &pref_kinds,
                    scopes: &[],
                    include_retired: false,
                };
                let mut priority: Vec<MemoryEntry> = self
                    .store
                    .query_memory(None, &pref_filter, reserved_target.saturating_mul(4).max(16))?
                    .into_iter()
                    .filter(|entry| entry.created_at_ms >= cutoff_ms)
                    .collect();
                let mut priority_ids: BTreeSet<EntityId> =
                    priority.iter().map(|entry| entry.entry_id).collect();
                for entry in &candidates {
                    if is_preference_or_correction(entry) && priority_ids.insert(entry.entry_id) {
                        priority.push(entry.clone());
                    }
                }
                priority.sort_by_key(|entry| std::cmp::Reverse(entry.created_at_ms));
                for entry in priority {
                    if recent.len() >= reserved_target {
                        break;
                    }
                    if recent_ids.insert(entry.entry_id) {
                        if let Some(bucket) = page_throttle_bucket(entry.git_path.as_deref()) {
                            *page_counts.entry(bucket).or_default() += 1;
                        }
                        recent.push(entry);
                    }
                }
            }

            let per_page_cap = self.config.max_recent_per_page;
            for entry in candidates {
                if recent.len() >= self.config.max_recent_entries {
                    break;
                }
                if recent_ids.contains(&entry.entry_id) {
                    continue;
                }
                if per_page_cap > 0
                    && let Some(bucket) = page_throttle_bucket(entry.git_path.as_deref())
                {
                    let count = page_counts.entry(bucket).or_default();
                    if *count >= per_page_cap {
                        continue;
                    }
                    *count += 1;
                }
                recent_ids.insert(entry.entry_id);
                recent.push(entry);
            }
        }
        let recent_rows: Vec<(EntityId, String)> = recent
            .iter()
            .map(|entry| {
                let snippet = bounded_excerpt(&entry.content, self.config.max_snippet_chars);
                (entry.entry_id, format_entry_line(entry, now_ms, &snippet))
            })
            .collect();

        // 2. Passages that fit what was said, each message on its own.
        //    `event.text_preview` already carries the header-stripped body.
        let mut found = Vec::new();
        let mut pictured = Vec::new();
        if self.config.max_query_hits > 0 {
            for event in &request.selected_events {
                found.extend(self.store.search_memory_sections(
                    request.agent_id,
                    &event.text_preview,
                    &filter,
                    LOOKED_AT,
                )?);
                // A page that names this very file is about it.
                for number in &event.attached {
                    let number = number.rsplit(':').next().unwrap_or(number);
                    let mut about = self.store.search_memory_sections(
                        request.agent_id, number, &filter, self.config.max_query_hits)?;
                    about.retain(|hit| hit.section.text.contains(number));
                    about.iter_mut().for_each(|hit| hit.matched.clear());
                    pictured.extend(about);
                }
            }
        }
        // 3. For each person who speaks, the note that is most about them.
        let mut people_candidates: Vec<(Option<EntityId>, String)> = Vec::new();
        let mut people_candidate_ids = BTreeSet::new();
        let mut asked = BTreeSet::new();
        if self.config.max_people > 0 {
            for event in &request.selected_events {
                let Some(sender) = &event.sender else { continue };
                if !asked.insert((&sender.domain, &sender.account)) {
                    continue;
                }
                // Two places have this account here: a note that says no more
                // than the number could be about either.
                let sure = !request.selected_events.iter().filter_map(|other| other.sender.as_ref())
                    .any(|other| other.account == sender.account && other.domain != sender.domain);
                let Some((hit, by_account)) = self.about(request.agent_id, sender, &event.text_preview, sure)? else {
                    continue;
                };
                let name = sender.names.first().map_or(sender.account.as_str(), String::as_str);
                let known = if by_account { "账号对得上" } else { "只有名字一样" };
                if let Some((entry_id, line)) = self.format_hit_line(&hit, &sender.names, now_ms)? {
                    if let Some(id) = entry_id
                        && !people_candidate_ids.insert(id)
                    {
                        continue;
                    }
                    people_candidates.push((
                        entry_id,
                        format!("- {name}（{known}）{}", line.trim_start_matches('-')),
                    ));
                }
            }
        }
        found.retain(|hit| f64::from(hit.score) >= self.config.min_query_score);
        found.sort_by(|a, b| b.score.total_cmp(&a.score));
        let mut recalled_candidates: Vec<(Option<EntityId>, String)> = Vec::new();
        let mut recalled_candidate_ids = BTreeSet::new();
        let recalled_candidate_cap = self
            .config
            .max_query_hits
            .saturating_add(self.config.max_people)
            .saturating_add(recent.len());
        for hit in pictured.into_iter().chain(found) {
            if recalled_candidates.len() >= recalled_candidate_cap {
                break;
            }
            let Some((entry_id, line)) = self.format_hit_line(&hit, &hit.matched, now_ms)? else {
                continue;
            };
            if let Some(id) = entry_id
                && !recalled_candidate_ids.insert(id)
            {
                continue;
            }
            if !recalled_candidates.iter().any(|(_, existing)| existing == &line) {
                recalled_candidates.push((entry_id, line));
            }
        }

        // 4. Committed MEMORY.md document preview (only committed, non-retired).
        let mut doc_preview: Option<(u64, String)> = None;
        if self.config.include_memory_index_doc && self.config.max_doc_preview_chars > 0
            && let Some(doc) = self
                .store
                .memory_document_at_path(request.agent_id, "MEMORY.md")?
            && !doc.retired
            && let Ok(bytes) = self.store.cas.read_object(&Digest(doc.digest.clone()))
            && let Ok(body) = String::from_utf8(bytes)
        {
            let trimmed = body.trim();
            if !trimmed.is_empty() {
                doc_preview = Some((
                    doc.revision,
                    bounded_excerpt(trimmed, self.config.max_doc_preview_chars),
                ));
            }
        }

        if recent_rows.is_empty()
            && recalled_candidates.is_empty()
            && people_candidates.is_empty()
            && doc_preview.is_none()
        {
            return Ok(None);
        }

        const RECENT: &str = "[最近记下来的事] 你的笔记摘要，时间与出处不等于原话本人。读全文用 memory.query，核对原话用 history.query。";
        const PEOPLE: &str = "[说话的人] 你的笔记里提到过他们。名字一样不一定是同一个人，账号一样才是。看全文用 memory.query。";
        const RELATED: &str = "[翻到的相关笔记] 按关键词匹配出来的旧笔记，别直接把里面的经历安到眼下说话的人头上。看全文用 memory.query，查原话用 history.query。";
        let limit = self.config.max_total_chars;

        // Upper-bound which recent rows can fit in `max_recent_chars` so we
        // reserve PEOPLE/RELATED space for hits that will NOT appear in RECENT.
        let tentative_recent_cap = if self.config.max_recent_chars > 0 {
            limit.min(self.config.max_recent_chars)
        } else {
            limit
        };
        let mut tentative_recent_ids = BTreeSet::new();
        let mut tentative_used = 0usize;
        let mut tentative_header = RECENT;
        for (id, line) in &recent_rows {
            let extra = usize::from(tentative_used > 0)
                + line.chars().count()
                + tentative_header.chars().count()
                + usize::from(!tentative_header.is_empty());
            if tentative_used + extra <= tentative_recent_cap {
                tentative_used += extra;
                tentative_header = "";
                tentative_recent_ids.insert(*id);
            }
        }

        // 按检索顺序为每节首条能连同标题、出处一起放下的非重复命中预留空间。
        let reserve = |header: &str,
                       rows: &[(Option<EntityId>, String)],
                       excluded: &BTreeSet<EntityId>,
                       cap: usize| {
            let header_size = header.chars().count() + 1;
            rows.iter()
                .filter(|(id, _)| id.is_none_or(|entry_id| !excluded.contains(&entry_id)))
                .map(|(_, row)| header_size + row.chars().count())
                .find(|&size| size <= cap)
                .map_or(0, |size| size + 1) // 两节之间的换行
        };
        let reserved = reserve(RELATED, &recalled_candidates, &tentative_recent_ids, limit);
        let for_people = reserve(
            PEOPLE,
            &people_candidates,
            &tentative_recent_ids,
            limit.saturating_sub(reserved),
        );
        let mut text = String::new();
        let mut used = 0;
        fn append_row(
            text: &mut String,
            used: &mut usize,
            header: &str,
            row: &str,
            cap: usize,
        ) -> bool {
            let extra = usize::from(!text.is_empty()) + row.chars().count()
                + header.chars().count() + usize::from(!header.is_empty());
            if *used + extra > cap {
                return false;
            }
            if !text.is_empty() {
                text.push('\n');
            }
            if !header.is_empty() {
                text.push_str(header);
                text.push('\n');
            }
            text.push_str(row);
            *used += extra;
            true
        }
        let recent_limit = limit.saturating_sub(reserved + for_people);
        let recent_cap = if self.config.max_recent_chars > 0 {
            recent_limit.min(self.config.max_recent_chars)
        } else {
            recent_limit
        };
        let mut emitted_ids = BTreeSet::new();
        let mut header = RECENT;
        for (id, line) in &recent_rows {
            if append_row(&mut text, &mut used, header, line, recent_cap) {
                header = "";
                emitted_ids.insert(*id);
            }
        }
        // Recompute RELATED reservation against the exact set emitted in RECENT,
        // so any recent entry clipped by budget stays protected for RELATED.
        let reserved_for_related = reserve(
            RELATED,
            &recalled_candidates,
            &emitted_ids,
            limit.saturating_sub(used),
        );
        header = PEOPLE;
        let mut emitted_people = 0usize;
        for (entry_id, person) in &people_candidates {
            if emitted_people >= self.config.max_people {
                break;
            }
            if entry_id.is_some_and(|id| emitted_ids.contains(&id)) {
                continue;
            }
            if append_row(
                &mut text,
                &mut used,
                header,
                person,
                limit.saturating_sub(reserved_for_related),
            ) {
                header = "";
                emitted_people += 1;
                if let Some(id) = entry_id {
                    emitted_ids.insert(*id);
                }
            }
        }
        header = RELATED;
        let mut emitted_recalled = 0usize;
        for (entry_id, hit) in &recalled_candidates {
            if emitted_recalled >= self.config.max_query_hits {
                break;
            }
            if entry_id.is_some_and(|id| emitted_ids.contains(&id)) {
                continue;
            }
            if append_row(&mut text, &mut used, header, hit, limit) {
                header = "";
                emitted_recalled += 1;
                if let Some(id) = entry_id {
                    emitted_ids.insert(*id);
                }
            }
        }
        if let Some((revision, preview)) = doc_preview {
            append_row(
                &mut text,
                &mut used,
                "",
                &format!("[MEMORY.md 入口 · 第 {revision} 版] {preview}"),
                limit,
            );
        }

        Ok((!text.is_empty()).then_some(text))
    }
}

#[async_trait]
impl HookHandler for MemoryRecallHandler {
    async fn handle(&self, payload: &HookPayload) -> anyhow::Result<HookResult> {
        let HookPayload::Custom { value, .. } = payload else {
            return Ok(HookResult::NoChange);
        };
        let request: ContextCollectRequest = serde_json::from_value(value.clone())?;
        let now_ms = chrono::Utc::now().timestamp_millis();
        let Some(text) = self.build_recall_text(&request, now_ms)? else {
            return Ok(HookResult::NoChange);
        };
        let bytes = ContributionPayload::seal(&text)?;
        let sealed = self.store.cas.seal_object(
            &bytes,
            "application/json",
            "context-contribution",
            "recent-memory-recall",
            1,
        )?;
        let tokens = u64::from(estimate_tokens(&text));
        Ok(HookResult::Contribute {
            items: vec![ContextContribution {
                key: CONTRIBUTION_KEY.into(),
                slot: ContributionSlot::TransientReminder,
                source: self.source(),
                scope: scope_wide(request.scope_id),
                input_revision: format!(
                    "recent-memory-recall:step-{}:window-{}",
                    request.step_no, request.window_id
                ),
                lifetime: ContributionLifetime::ThisRequest,
                required: false,
                budget_tokens: tokens,
                tokens,
                data: sealed.object,
                prepared_at_ms: now_ms,
            }],
        })
    }
}

pub struct MemoryRecallContributionPlugin;

impl Plugin for MemoryRecallContributionPlugin {
    type Config = MemoryRecallPluginConfig;
    type Input = MemoryRecallPluginConfig;
    type PrepareError = std::convert::Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(UNIT_ID)
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(HookRegistry::NAME)
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let registry = ctx
            .try_service::<HookRegistry>()
            .map_err(std::io::Error::other)?;
        let artifact_digest = shenko_kernel::native_artifact::native_artifact_digest()
            .map_err(std::io::Error::other)?;
        let entry = HookEntry::new(
            HookSpec {
                hook_id: hook_id(),
                plugin_id: plugin_id(),
                point: HookPointId::CONTEXT_COLLECT,
                name: UNIT_ID.into(),
                schema_version: HOOK_SCHEMA_VERSION,
                point_major: STANDARD_HOOK_POINT_MAJOR,
                implementation: VersionRef {
                    artifact: ArtifactRef {
                        digest: artifact_digest,
                        locator: format!("builtin:{UNIT_ID}"),
                    },
                    symbol: "recent_memory_recall.context_collect".into(),
                    schema: SchemaRef {
                        name: "context-collect".into(),
                        major: STANDARD_HOOK_POINT_MAJOR,
                        digest: shenko_kernel::native_artifact::native_schema_digest(
                            "context-collect",
                            STANDARD_HOOK_POINT_MAJOR,
                        ),
                    },
                },
                after: Vec::new(),
                before: Vec::new(),
                requires: Vec::new(),
                possible_model_call: false,
                deterministic: false,
            },
            Arc::new(MemoryRecallHandler {
                store: Arc::clone(&input.store),
                config: input.config.clone(),
            }),
        );
        let publication = registry
            .install_generation(vec![entry])
            .map_err(std::io::Error::other)?;
        ctx.effect_sync(move || {
            let _ = registry.withdraw_generation(&publication);
        })
        .map_err(std::io::Error::other)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_kernel::Supervisor;
    use shenko_store::MemoryEntry;
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::{BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration};
    use shenko_types::plugin_runtime::SelectedEventSummary;
    use shenko_types::subject::{
        GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
    };
    use shenko_types::task::TaskRecord;

    fn init_test_subject(store: &Store) -> SubjectBranchHead {
        let agent = EntityId::new();
        let genesis_id = EntityId::new();
        let first_id = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
        let object = store
            .cas
            .seal_object(b"recall test fixture", "text/plain", "fixture", "raw", 1)
            .unwrap()
            .object;
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: object.clone(),
            initial_profile_ref: object.clone(),
            home_manifest_ref: object.clone(),
            bootstrap_event_ref: object.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("recall-test".into()),
            genesis_ref: GenesisRef { ledger_id, genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: precommit,
            next_step_id: first_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first = SubjectStep {
            step_id: first_id,
            branch_id: head.branch_id.clone(),
            step_no: 1,
            expected_parent_commit: precommit,
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            state: SubjectStepState::Planned,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        };
        let root = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
        store.initialize_genesis(&genesis, &head, &first, &root).unwrap();
        store.load_subject(agent).unwrap().0
    }

    #[tokio::test]
    async fn memory_recall_surfaces_recent_entries_fts_hits_and_omits_retired() {
        let dir = std::env::temp_dir().join(format!("shenko-mem-recall-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let head = init_test_subject(&store);
        let agent_id = head.agent_id;
        let scope_id = EntityId(head.branch_id.0);

        let now_ms = chrono::Utc::now().timestamp_millis();
        // Recent live entry (8 minutes ago).
        let mut recent_entry = MemoryEntry::new(agent_id, "已完成量子纠错合成案例的中立深度分析报告并发送");
        recent_entry.created_at_ms = now_ms - 8 * 60_000;
        store.insert_memory_entry(&recent_entry).unwrap();

        // Older live entry (5 days ago) matched by query term.
        let mut older_entry = MemoryEntry::new(agent_id, "量子纠错基准测试参数固定为 d=7");
        older_entry.created_at_ms = now_ms - 5 * 86_400_000;
        store.insert_memory_entry(&older_entry).unwrap();

        // Forgotten entry must NEVER be surfaced.
        let mut retired_entry = MemoryEntry::new(agent_id, "已遗忘的旧草稿量子纠错参数");
        retired_entry.created_at_ms = now_ms - 2 * 60_000;
        retired_entry.deleted = true;
        store.insert_memory_entry(&retired_entry).unwrap();

        let supervisor = Supervisor::new(RuntimeGeneration("recall-test".into()));
        supervisor.publish_services().await.unwrap();
        let fiber = supervisor
            .spawn(
                MemoryRecallContributionPlugin,
                MemoryRecallPluginConfig {
                    store: Arc::clone(&store),
                    config: MemoryRecallConfig { max_query_hits: 1, ..Default::default() },
                },
            )
            .await
            .unwrap();

        let request = ContextCollectRequest {
            agent_id,
            scope_id,
            step_no: 12,
            window_id: EntityId::new(),
            window_generation: 1,
            window_covers_through: None,
            compacted_through: None,
            leaf_seq: None,
            selected_events: vec![SelectedEventSummary {
                event_id: EntityId::new(),
                raw_event_id: None,
                source: "web_ui".into(),
                conversation_key: Some("web_ui".into()),
                text_preview: "查一下此前讨论的「量子纠错」参数，能否确认最早记录，给我原始出处".into(),
                attached: Vec::new(), sender: None,
            }],
        };

        let dispatch = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(&request).unwrap(),
            })
            .await;
        assert_eq!(dispatch.contributions.len(), 1);
        let bytes = store
            .cas
            .read_object(&dispatch.contributions[0].data.digest)
            .unwrap();
        let text = ContributionPayload::read(&bytes).unwrap();
        assert!(text.contains("[最近记下来的事]") && text.contains("中立深度分析报告"), "{text}");
        assert!(text.contains("[翻到的相关笔记]") && text.contains("量子纠错基准测试参数"), "{text}");
        assert!(!text.contains("已遗忘的旧草稿"), "retired memory must never surface: {text}");

        // With one slot, a newer entry containing the same words in reverse
        // order must not displace the explicitly quoted original phrase.
        for (days, body) in [(7, "original red fox"), (6, "newer fox red")] {
            let mut entry = MemoryEntry::new(agent_id, body);
            entry.created_at_ms = now_ms - days * 86_400_000;
            store.insert_memory_entry(&entry).unwrap();
        }
        let mut phrase = request.clone();
        phrase.selected_events[0].text_preview = "查「red fox」的原话".into();
        let dispatch = supervisor.hooks.snapshot().dispatch(&HookPayload::Custom {
            point: HookPointId::CONTEXT_COLLECT,
            value: serde_json::to_value(&phrase).unwrap(),
        }).await;
        assert_eq!(dispatch.contributions.len(), 1);
        let bytes = store.cas.read_object(&dispatch.contributions[0].data.digest).unwrap();
        let text = ContributionPayload::read(&bytes).unwrap();
        assert!(text.contains("original red fox"), "{text}");
        assert!(!text.contains("newer fox red"), "{text}");

        // A full recent page must not crowd out a late match or its source.
        for i in 0..8 {
            let mut note = MemoryEntry::new(agent_id, format!("{i}{}", "无关".repeat(100)));
            note.created_at_ms = now_ms - i * 1000;
            note.source = Some("出".repeat(64));
            note.applicability = Some("用".repeat(56));
            store.insert_memory_entry(&note).unwrap();
        }
        let mut old = MemoryEntry::new(agent_id, format!("{}旧笔记中的蓝色风铃", "长文".repeat(240)));
        old.created_at_ms = now_ms - 9 * 86_400_000;
        old.source = Some("原始会话甲".into());
        store.insert_memory_entry(&old).unwrap();
        phrase.selected_events[0].text_preview = "核对「蓝色风铃」".into();
        let mut handler = MemoryRecallHandler { store: store.clone(), config: MemoryRecallConfig::default() };
        let text = handler.build_recall_text(&phrase, now_ms).unwrap().unwrap();
        assert!(text.chars().count() <= handler.config.max_total_chars);
        assert!(text.contains("[翻到的相关笔记]") && text.contains("蓝色风铃") && text.contains("原始会话甲"));
        assert!(text.contains("[最近记下来的事]"));
        handler.config.max_total_chars = 120;
        assert!(handler.build_recall_text(&phrase, now_ms).unwrap().is_none());

        // 首条相关笔记自身超限。近期一节约 180 字，会挤掉约 150 字的次条命中。
        let now_ms = now_ms + 1_000;
        let mut recent = MemoryEntry::new(agent_id, "近".repeat(40));
        recent.created_at_ms = now_ms;
        let mut large = MemoryEntry::new(agent_id, format!("白色纸船{}", "甲".repeat(160)));
        large.created_at_ms = now_ms - 2 * 86_400_000;
        let mut small = MemoryEntry::new(agent_id, "白色纸船");
        small.created_at_ms = now_ms - 3 * 86_400_000;
        small.source = Some("原稿".into());
        for entry in [&recent, &large, &small] {
            store.insert_memory_entry(entry).unwrap();
        }
        phrase.selected_events[0].text_preview = "「白色纸船」".into();
        handler.config.max_recent_entries = 1;
        handler.config.max_query_hits = 2;
        handler.config.max_total_chars = 260;
        let text = handler.build_recall_text(&phrase, now_ms).unwrap().unwrap();
        assert!(text.chars().count() <= 260);
        assert!(text.contains("[翻到的相关笔记]") && text.contains("白色纸船") && text.contains("原稿"), "{text}");
        assert!(!text.contains("[最近记下来的事]"), "{text}");

        // A picture without a word finds the note that names it.
        let number = format!("blake3:{}", "5e".repeat(32));
        let mut meme = MemoryEntry::new(agent_id, format!("「纸船开走了」是说话题被带跑。图 {number}"));
        meme.created_at_ms = now_ms - 9 * 86_400_000;
        store.insert_memory_entry(&meme).unwrap();
        phrase.selected_events[0].text_preview = "（附 7.jpg）".into();
        assert!(!handler.build_recall_text(&phrase, now_ms).unwrap().unwrap().contains("话题被带跑"));
        phrase.selected_events[0].attached = vec![number];
        assert!(handler.build_recall_text(&phrase, now_ms).unwrap().unwrap().contains("话题被带跑"));

        // Who speaks brings the note about them before one that mentions them.
        for text in ["今天小木叶也在群里看比赛", "小木叶：喜欢机械键盘，账号 A460FAFF，小号 abcde_2"] {
            let mut note = MemoryEntry::new(agent_id, format!("记一笔\n{text}"));
            if text.starts_with('小') { note.content = text.into(); }
            note.created_at_ms = now_ms - 9 * 86_400_000;
            store.insert_memory_entry(&note).unwrap();
        }
        let sender = |account: &str| Some(EventSender {
            domain: "qq//a".into(), account: account.into(), names: vec!["小木叶".into()] });
        phrase.selected_events[0].attached.clear();
        handler.config = MemoryRecallConfig::default();
        for (account, known) in [("A460FAFF", "小木叶（账号对得上）"), ("B7770000", "小木叶（只有名字一样）"),
            ("460FAF", "小木叶（只有名字一样）"), ("abcde", "小木叶（只有名字一样）"), ("abcde_2", "小木叶（账号对得上）")] {
            phrase.selected_events[0].sender = sender(account);
            let text = handler.build_recall_text(&phrase, now_ms).unwrap().unwrap();
            assert!(text.contains(known) && text.contains("喜欢机械键盘") && !text.contains("看比赛"), "{text}");
        }

        // The same number in another place is somebody else, so it proves nothing.
        let mut both = phrase.clone();
        both.selected_events[0].sender = sender("A460FAFF");
        let mut other = both.selected_events[0].clone();
        other.sender = Some(EventSender {
            domain: "discord//b".into(), account: "A460FAFF".into(), names: vec!["小红帽".into()] });
        both.selected_events.push(other);
        let text = handler.build_recall_text(&both, now_ms).unwrap().unwrap();
        assert!(text.contains("小木叶（只有名字一样）") && !text.contains("账号对得上") && !text.contains("小红帽"), "{text}");

        // An account that only the page name has is enough, also when the
        // message quotes the exact words of another note.
        let knowledge = Arc::new(crate::GitKnowledgeStore::open(dir.join("pages")).unwrap());
        let pages = crate::MemoryDocumentStore::open(store.clone(), knowledge).unwrap();
        let mut own = MemoryEntry::new(agent_id, "爱吃辣");
        own.created_at_ms = now_ms - 9 * 86_400_000;
        own.git_path = Some("people/C35D0011.md".into());
        store.insert_memory_entry(&own).unwrap();
        pages.write_pages(agent_id, scope_id).unwrap();
        phrase.selected_events[0].text_preview = "谁说的「喜欢机械键盘」".into();
        phrase.selected_events[0].sender = Some(EventSender {
            domain: "qq//a".into(), account: "C35D0011".into(), names: vec!["叶".into()] });
        let text = handler.build_recall_text(&phrase, now_ms).unwrap().unwrap();
        assert!(text.contains("叶（账号对得上）") && text.contains("爱吃辣"), "{text}");

        // Withdrawal removes the hook completely.
        fiber.dispose().await.unwrap();
        let after = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(&request).unwrap(),
            })
            .await;
        assert!(after.contributions.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn related_snippet_keeps_the_note_or_its_opening_and_match() {
        let opening = "以下记录已经作废";
        let term = "蓝色风铃";
        let short = format!("{opening}{}{term}的记录。结束", "甲".repeat(132));
        assert_eq!(short.chars().count(), 150);
        assert_eq!(related_snippet(&short, term, 180), short);

        let long = format!("{opening}{}{term}", "甲".repeat(500));
        let snippet = related_snippet(&long, term, 80);
        assert_eq!(snippet.chars().count(), 80);
        assert!(snippet.starts_with(opening) && snippet.contains('…') && snippet.ends_with(term));
        assert_eq!(related_snippet(&long, term, 4), term);
        assert_eq!(related_snippet(&long, term, 0), "");
        // Lower case of the first letter is two characters.
        assert!(related_snippet(&format!("İ{}橘猫", "甲".repeat(180)), "橘猫", 180).ends_with("橘猫"));
    }

    #[test]
    fn small_budget_keeps_recent_note_with_short_header() {
        let dir = std::env::temp_dir().join(format!("shenko-mem-small-budget-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let head = init_test_subject(&store);
        let agent_id = head.agent_id;
        let scope_id = EntityId(head.branch_id.0);
        let now_ms = chrono::Utc::now().timestamp_millis();

        // Single recent note formatted to ~64+ chars must survive max_total_chars=160.
        let mut entry = MemoryEntry::new(agent_id, "蓝鲸实验确认完成");
        entry.created_at_ms = now_ms - 60_000;
        let rendered_line = format_entry_line(&entry, now_ms, &entry.content);
        assert!(rendered_line.chars().count() >= 64, "line len={}", rendered_line.chars().count());
        store.insert_memory_entry(&entry).unwrap();

        let request = ContextCollectRequest {
            agent_id,
            scope_id,
            step_no: 1,
            window_id: EntityId::new(),
            window_generation: 1,
            window_covers_through: None,
            compacted_through: None,
            leaf_seq: None,
            selected_events: vec![],
        };
        let handler = MemoryRecallHandler {
            store: Arc::clone(&store),
            config: MemoryRecallConfig {
                max_total_chars: 160,
                include_memory_index_doc: false,
                ..Default::default()
            },
        };
        let text = handler
            .build_recall_text(&request, now_ms)
            .unwrap()
            .expect("small budget (160 chars) must keep a single recent note");
        assert!(text.chars().count() <= 160, "exceeded budget: {}", text.chars().count());
        assert!(text.contains("[最近记下来的事]") && text.contains("蓝鲸实验确认完成"), "{text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_throttles_bulk_pages_preserves_preferences_and_keeps_people_related_budget() {
        let dir = std::env::temp_dir().join(format!("shenko-mem-budget-fair-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let head = init_test_subject(&store);
        let agent_id = head.agent_id;
        let scope_id = EntityId(head.branch_id.0);
        let now_ms = chrono::Utc::now().timestamp_millis();

        // Two older preference/correction notes written 11 hours ago.
        let mut pref_a = MemoryEntry::new(agent_id, "主人偏好甲：周报只给三行要点，不要写套话");
        pref_a.kind = "preference".into();
        pref_a.created_at_ms = now_ms - 11 * 3_600_000;
        store.insert_memory_entry(&pref_a).unwrap();

        let mut pref_b = MemoryEntry::new(agent_id, "纠偏乙：讨论配方时不要擅自替换主料");
        pref_b.kind = "correction".into();
        pref_b.created_at_ms = now_ms - 10 * 3_600_000;
        store.insert_memory_entry(&pref_b).unwrap();

        // 12 bulk glossary entries written across same page & same directory prefix in last 2 hours.
        for i in 0..12 {
            let mut bulk = MemoryEntry::new(
                agent_id,
                format!("批量词条{i:02}：{}", "基础通识词典解释占位文本".repeat(12)),
            );
            bulk.git_path = Some(if i % 2 == 0 {
                "glossary/spices.md".into()
            } else {
                "glossary/herbs.md".into()
            });
            bulk.created_at_ms = now_ms - (i + 1) * 60_000;
            store.insert_memory_entry(&bulk).unwrap();
        }

        // Two diverse notes on other pages.
        let mut garden = MemoryEntry::new(agent_id, "阳台迷迭香今天换了陶盆");
        garden.git_path = Some("life/garden.md".into());
        garden.created_at_ms = now_ms - 3 * 3_600_000;
        store.insert_memory_entry(&garden).unwrap();

        // Older speaker note and older related notes to prove PEOPLE + RELATED keep ample budget.
        let mut speaker_note = MemoryEntry::new(agent_id, "周明远：账号 ACC_DEMO_8899，负责每周五灶台排班");
        speaker_note.created_at_ms = now_ms - 6 * 86_400_000;
        store.insert_memory_entry(&speaker_note).unwrap();

        for idx in 1..=3 {
            let mut related = MemoryEntry::new(
                agent_id,
                format!("秘制红烧鱼头做法第{idx}版：小火慢炖配紫苏叶，细节{}", "说明".repeat(25)),
            );
            related.created_at_ms = now_ms - (idx + 7) * 86_400_000;
            store.insert_memory_entry(&related).unwrap();
        }

        let request = ContextCollectRequest {
            agent_id,
            scope_id,
            step_no: 42,
            window_id: EntityId::new(),
            window_generation: 1,
            window_covers_through: None,
            compacted_through: None,
            leaf_seq: None,
            selected_events: vec![SelectedEventSummary {
                event_id: EntityId::new(),
                raw_event_id: None,
                source: "qq-official".into(),
                conversation_key: Some("qq-official:group:demo".into()),
                text_preview: "今晚准备按秘制红烧鱼头做法开灶，顺便确认下紫苏叶和火候".into(),
                attached: Vec::new(),
                sender: Some(EventSender {
                    domain: "qq-official//demo".into(),
                    account: "ACC_DEMO_8899".into(),
                    names: vec!["周明远".into()],
                }),
            }],
        };

        let handler = MemoryRecallHandler {
            store: Arc::clone(&store),
            config: MemoryRecallConfig::default(),
        };
        let text = handler.build_recall_text(&request, now_ms).unwrap().unwrap();
        assert!(text.chars().count() <= handler.config.max_total_chars, "over total budget: {}", text.chars().count());

        // Both older preference/correction entries survived despite 12 newer bulk glossary entries.
        assert!(text.contains("主人偏好甲：周报只给三行要点"), "preference floor missing: {text}");
        assert!(text.contains("纠偏乙：讨论配方时不要擅自替换主料"), "correction floor missing: {text}");
        // Non-glossary diverse recent note also survived.
        assert!(text.contains("阳台迷迭香今天换了陶盆"), "diverse recent note crowded out: {text}");
        // Bulk glossary prefix is throttled to at most max_recent_per_page (2) entries in RECENT.
        let glossary_hits = text.matches("批量词条").count();
        assert!(glossary_hits <= 2, "glossary prefix should be capped at 2, got {glossary_hits}: {text}");
        // PEOPLE and multiple RELATED hits survived without being starved by RECENT.
        assert!(text.contains("[说话的人]") && text.contains("周明远（账号对得上）"), "PEOPLE starved: {text}");
        assert!(text.contains("[翻到的相关笔记]"), "RELATED starved: {text}");
        let related_hits = text.matches("秘制红烧鱼头做法第").count();
        assert!(related_hits >= 2, "expected multiple RELATED hits to fit alongside RECENT+PEOPLE, got {related_hits}: {text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_entry_trimmed_by_char_budget_still_surfaces_in_related_and_people() {
        let dir = std::env::temp_dir().join(format!("shenko-mem-clipped-recent-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let head = init_test_subject(&store);
        let agent_id = head.agent_id;
        let scope_id = EntityId(head.branch_id.0);
        let now_ms = chrono::Utc::now().timestamp_millis();

        // 7 newer distinct-page ~180-char recent notes fill the 1200-char RECENT budget.
        for i in 0..7 {
            let mut filler = MemoryEntry::new(
                agent_id,
                format!("第{i}页日常巡检记录：{}", "常规设备点检与温湿度核对内容".repeat(12)),
            );
            filler.git_path = Some(format!("topic_{i}/log.md"));
            filler.created_at_ms = now_ms - (i + 1) * 60_000;
            store.insert_memory_entry(&filler).unwrap();
        }

        // The 8th distinct-page recent note gets clipped out of RECENT by max_recent_chars=1200,
        // yet it is the ONLY strong match for the current message.
        let mut clipped_hit = MemoryEntry::new(
            agent_id,
            format!(
                "秘制青花椒烤鱼配方：出炉前淋热油激香，{}",
                "配菜与火候微调细节记录".repeat(12)
            ),
        );
        clipped_hit.git_path = Some("topic_7/recipe.md".into());
        clipped_hit.created_at_ms = now_ms - 8 * 60_000;
        store.insert_memory_entry(&clipped_hit).unwrap();

        let request = ContextCollectRequest {
            agent_id,
            scope_id,
            step_no: 50,
            window_id: EntityId::new(),
            window_generation: 1,
            window_covers_through: None,
            compacted_through: None,
            leaf_seq: None,
            selected_events: vec![SelectedEventSummary {
                event_id: EntityId::new(),
                raw_event_id: None,
                source: "qq-official".into(),
                conversation_key: Some("qq-official:group:demo".into()),
                text_preview: "今晚打算复刻秘制青花椒烤鱼配方，注意热油激香步骤".into(),
                attached: Vec::new(),
                sender: None,
            }],
        };

        let handler = MemoryRecallHandler {
            store: Arc::clone(&store),
            config: MemoryRecallConfig::default(),
        };
        let text = handler.build_recall_text(&request, now_ms).unwrap().unwrap();
        assert!(text.chars().count() <= handler.config.max_total_chars);
        assert!(
            text.contains("[翻到的相关笔记]") && text.contains("秘制青花椒烤鱼配方"),
            "recent candidate clipped by max_recent_chars must still surface in RELATED: {text}"
        );
        let before_related = text.split("[翻到的相关笔记]").next().unwrap_or_default();
        assert!(
            !before_related.contains("秘制青花椒烤鱼配方"),
            "test fixture must confirm the 8th note was actually clipped from RECENT: {text}"
        );
        // Must appear once (in RELATED), not duplicated across sections.
        assert_eq!(
            text.matches(&clipped_hit.entry_id.to_string()).count(),
            1,
            "clipped entry should appear exactly once: {text}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
