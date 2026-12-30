//! The subject's own interests as a pluggable perception
//! (`perception.own-interests`).
//!
//! An interest is an ordinary page `/memory/interests/<name>.md` that the
//! subject writes itself. While no message is waiting, this unit says which
//! ones are open, how long ago each was touched and where it was left. It is
//! silent when there are none, and it never asks for anything: starting,
//! going on, resting and giving up are the subject's own (research-memory.md
//! 14.6).

use std::{borrow::Cow, convert::Infallible, sync::Arc};

use chrono::{DateTime, Utc};
use cordis_core::{Context, InjectSpec, Plugin, Service};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shenko_context_policy::contribution::ContributionPayload;
use shenko_context_policy::{ContributionError, ContributionProvider, ContributionRegistry, ContributionScope};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use shenko_types::plugin_runtime::{
    ContextContribution, ContributionKind, ContributionLifetime, ContributionSlot, ContributionSource,
};

pub const UNIT_ID: &str = "perception.own-interests";
const FOLDER: &str = "interests/";
const TTL_MS: i64 = 60_000;

fn plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(0x3c1d7f60_92ab_4e58_8b1f_64d02e9a7c15))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OwnInterestsConfig {
    /// Interests named in one reading, the last touched first.
    pub max_interests: usize,
    /// Characters quoted from where each was left.
    pub excerpt_chars: usize,
}

impl Default for OwnInterestsConfig {
    fn default() -> Self {
        Self { max_interests: 5, excerpt_chars: 160 }
    }
}

impl OwnInterestsConfig {
    pub fn default_config() -> Value {
        let Self { max_interests, excerpt_chars } = Self::default();
        serde_json::json!({ "max_interests": max_interests, "excerpt_chars": excerpt_chars })
    }

    pub fn config_from_json(value: &Value) -> Result<Self, String> {
        let config: Self = serde_json::from_value(value.clone()).map_err(|error| format!("own-interests: {error}"))?;
        if !(1..=20).contains(&config.max_interests) || !(20..=1_000).contains(&config.excerpt_chars) {
            return Err("own-interests: max_interests must be in 1..=20 and excerpt_chars in 20..=1000".into());
        }
        Ok(config)
    }
}

/// The last thing written on an interest's page, or nothing once the subject
/// has laid the interest aside.
fn left_at(page: &str, limit: usize) -> Option<String> {
    let body = page.strip_prefix("---\n").and_then(|rest| rest.split_once("\n---\n")).map_or(page, |(_, body)| body);
    let lines = || body.lines().map(|line| line.trim().trim_start_matches(['-', '*', ' ']));
    let state = lines().filter_map(|line| line.strip_prefix("状态：").or_else(|| line.strip_prefix("状态:"))).next_back();
    if state.is_some_and(|state| ["放一放", "不做了"].iter().any(|word| state.contains(word))) {
        return None;
    }
    let last = lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#') && !line.starts_with("状态"))
        .next_back()
        .unwrap_or("还没写内容");
    let mut text: String = last.chars().take(limit).collect();
    if last.chars().count() > limit {
        text.push('…');
    }
    Some(text)
}

fn ago(now: DateTime<Utc>, then_ms: i64) -> String {
    let minutes = (now.timestamp_millis() - then_ms).max(0) / 60_000;
    match minutes {
        0..60 => format!("{minutes} 分钟前"),
        60..2_880 => format!("{} 小时前", minutes / 60),
        _ => format!("{} 天前", minutes / 1_440),
    }
}

/// `open` holds each interest's page, when it was last written and its end.
pub fn own_interests_text(now: DateTime<Utc>, open: &[(String, i64, String)], more: usize) -> Option<String> {
    if open.is_empty() {
        return None;
    }
    let mut text = "[你自己的兴趣] 你自己开着的：".to_owned();
    for (page, at_ms, left) in open {
        text.push_str(&format!("\n- /memory/{page}，{}写过，停在：{left}", ago(now, *at_ms)));
    }
    if more > 0 {
        text.push_str(&format!("\n另外还有 {more} 个，在 /memory/interests/。"));
    }
    Some(text)
}

struct OwnInterestsProvider {
    store: Arc<Store>,
    agent_id: EntityId,
    config: OwnInterestsConfig,
}

impl OwnInterestsProvider {
    fn text(&self, now: DateTime<Utc>) -> anyhow::Result<Option<String>> {
        if self.store.pending_inbox_summary(self.agent_id)?.iter().any(|source| source.fresh > 0) {
            return Ok(None);
        }
        let mut open = Vec::new();
        for page in self.store.memory_documents(self.agent_id, false)? {
            if !page.path.starts_with(FOLDER) {
                continue;
            }
            let bytes = self.store.cas.read_object(&Digest(page.digest))?;
            if let Some(left) = left_at(&String::from_utf8_lossy(&bytes), self.config.excerpt_chars) {
                open.push((page.path, page.updated_at_ms, left));
            }
        }
        let more = open.len().saturating_sub(self.config.max_interests);
        open.truncate(self.config.max_interests);
        Ok(own_interests_text(now, &open, more))
    }
}

impl ContributionProvider for OwnInterestsProvider {
    fn manifest(&self) -> ContributionSource {
        ContributionSource {
            plugin_id: plugin_id(),
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            artifact_digest: None,
            kind: ContributionKind::Perception,
        }
    }

    fn prepare(&self, scope: &ContributionScope) -> Result<Vec<ContextContribution>, ContributionError> {
        let failed = |error: anyhow::Error| ContributionError::Provider {
            provider: UNIT_ID.into(),
            reason: format!("{error:#}"),
        };
        let now = Utc::now();
        let Some(text) = self.text(now).map_err(failed)? else { return Ok(Vec::new()) };
        let bytes = ContributionPayload::seal(&text).map_err(|error| failed(anyhow::anyhow!("{error}")))?;
        let sealed = self
            .store
            .cas
            .seal_object(&bytes, "application/json", "context-contribution", "own-interests", 1)
            .map_err(|error| failed(error.into()))?;
        let tokens = u64::from(shenko_context_policy::policy::estimate_tokens(&text));
        let now_ms = now.timestamp_millis();
        Ok(vec![ContextContribution {
            key: UNIT_ID.into(),
            slot: ContributionSlot::TransientReminder,
            source: self.manifest(),
            scope: scope.clone(),
            input_revision: format!("own-interests:{now_ms}"),
            lifetime: ContributionLifetime::ExpiresAtMillis { expires_at_ms: now_ms + TTL_MS },
            required: false,
            budget_tokens: tokens,
            tokens,
            data: sealed.object,
            prepared_at_ms: now_ms,
        }])
    }
}

pub struct OwnInterestsPluginConfig {
    pub store: Arc<Store>,
    pub agent_id: EntityId,
    pub config: OwnInterestsConfig,
}

pub struct OwnInterestsPlugin;

impl Plugin for OwnInterestsPlugin {
    type Config = OwnInterestsPluginConfig;
    type Input = OwnInterestsPluginConfig;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(UNIT_ID)
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(ContributionRegistry::NAME)
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, input: &Self::Input) -> Result<(), Self::ApplyError> {
        let provider = Arc::new(OwnInterestsProvider {
            store: Arc::clone(&input.store),
            agent_id: input.agent_id,
            config: input.config.clone(),
        });
        let reader = Arc::clone(&provider);
        crate::contribution_refresh::start(
            ctx, "own-interests", Arc::clone(&input.store), input.agent_id, 1_000, provider,
            move |scope| Ok((reader.prepare(scope)?, Some(TTL_MS / 2))),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_interests_say_where_they_were_left_and_laid_aside_ones_are_silent() {
        let page = "---\ndocument_id: x\n---\n\n# 谱面\n\n喜欢它的节奏。\n\n## 2026-12-28\n\n- 下一步：弄懂为什么副歌要换手。\n";
        assert_eq!(left_at(page, 160).as_deref(), Some("下一步：弄懂为什么副歌要换手。"));
        assert_eq!(left_at(page, 4).as_deref(), Some("下一步：…"));
        assert_eq!(left_at(&format!("{page}\n状态：放一放\n"), 160), None);
        // The newest state counts.
        assert!(left_at(&format!("状态：不做了\n{page}\n状态：在做\n"), 160).is_some());

        let now = DateTime::from_timestamp_millis(1_800_000_000_000).unwrap();
        assert_eq!(own_interests_text(now, &[], 0), None);
        let open = [("interests/谱面.md".to_owned(), now.timestamp_millis() - 3 * 86_400_000, "换手".to_owned())];
        let text = own_interests_text(now, &open, 1).unwrap();
        assert!(text.contains("/memory/interests/谱面.md，3 天前写过，停在：换手") && text.contains("还有 1 个"), "{text}");
        assert!(OwnInterestsConfig::config_from_json(&OwnInterestsConfig::default_config()).is_ok());
        assert!(OwnInterestsConfig::config_from_json(&serde_json::json!({ "max_interests": 0 })).is_err());
    }
}
