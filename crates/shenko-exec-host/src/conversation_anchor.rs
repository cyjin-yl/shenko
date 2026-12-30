//! Pluggable per-conversation recent anchor plugin on `HookPointId::CONTEXT_COLLECT`.
//!
//! When a global context compaction pushes Conversation X's recent exchange out
//! of the live prompt window (for example due to noisy bursts in Conversations
//! Y and Z), this plugin surfaces a bounded, factual excerpt of Conversation
//! X's most recent compacted turns (user messages + subject's own outbound
//! replies and their truthful ledger status) as a `ThisRequest` context
//! contribution.
//!
//! Strictly K7/K8/K9 compliant:
//! - Registered via Cordis `Plugin` lifecycle onto `HookPointId::CONTEXT_COLLECT`
//!   and withdrawn on disposal.
//! - Configurable, disableable, and replaceable without touching `shenko-subject`.
//! - Purely factual, provenance-bearing observation; zero lecturing, zero
//!   blocking, zero keyword hacks, and zero platform-specific branching.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use async_trait::async_trait;
use cordis_core::{Context, InjectSpec, Plugin, Service};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
use shenko_context_policy::{
    HistoryItem, HistorySource, ItemKind, StoreHistory, bounded_excerpt,
    conversation_display_label, estimate_tokens, outbound_excerpt,
};
use shenko_kernel::hooks::{
    HOOK_SCHEMA_VERSION, HookEntry, HookHandler, HookPayload, HookPointId, HookRegistry,
    HookResult, HookSpec, STANDARD_HOOK_POINT_MAJOR,
};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::object::{ArtifactRef, SchemaRef, VersionRef};
use shenko_types::plugin_runtime::{
    ContextCollectRequest, ContextContribution, ContributionKind, ContributionLifetime,
    ContributionSlot, ContributionSource,
};

pub const UNIT_ID: &str = "continuity.conversation-anchor";
pub const CONTRIBUTION_KEY: &str = "continuity.conversation-anchor";

fn plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(
        0x4b7d2c19_8f31_4a0e_9d64_3c8e5f1a2b07,
    ))
}

fn hook_id() -> EntityId {
    EntityId::derived("shenko.continuity.conversation-anchor.hook.v1", b"context.collect")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversationAnchorConfig {
    /// Maximum distinct active conversations anchored per step.
    pub max_conversations: usize,
    /// Maximum compacted history items surfaced per anchored conversation.
    pub max_items_per_conversation: usize,
    /// Bounded backward scan window from `compacted_through` (in seq units).
    pub lookback_events: u64,
    /// Maximum characters kept per surfaced item excerpt.
    pub max_excerpt_chars: usize,
    /// Maximum total characters across the whole anchor contribution.
    pub max_total_chars: usize,
    /// Skip anchoring a conversation that already has at least this many
    /// messages visible verbatim in the uncompacted live tail.
    pub skip_if_live_items_at_least: usize,
}

impl Default for ConversationAnchorConfig {
    fn default() -> Self {
        Self {
            max_conversations: 4,
            max_items_per_conversation: 6,
            lookback_events: 600,
            max_excerpt_chars: 280,
            max_total_chars: 3200,
            skip_if_live_items_at_least: 2,
        }
    }
}

impl ConversationAnchorConfig {
    pub fn default_config() -> Value {
        let d = Self::default();
        serde_json::json!({
            "max_conversations": d.max_conversations,
            "max_items_per_conversation": d.max_items_per_conversation,
            "lookback_events": d.lookback_events,
            "max_excerpt_chars": d.max_excerpt_chars,
            "max_total_chars": d.max_total_chars,
            "skip_if_live_items_at_least": d.skip_if_live_items_at_least,
        })
    }

    pub fn config_from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "conversation-anchor configuration must be an object".to_string())?;
        let def = Self::default();
        let usize_field = |key: &str, fallback: usize, max: usize| -> Result<usize, String> {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| *n <= max)
                    .ok_or_else(|| format!("conversation-anchor {key} must be an integer in 0..={max}")),
            }
        };
        let u64_field = |key: &str, fallback: u64, max: u64| -> Result<u64, String> {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .filter(|n| *n <= max)
                    .ok_or_else(|| format!("conversation-anchor {key} must be an integer in 0..={max}")),
            }
        };
        Ok(Self {
            max_conversations: usize_field("max_conversations", def.max_conversations, 16)?,
            max_items_per_conversation: usize_field(
                "max_items_per_conversation",
                def.max_items_per_conversation,
                20,
            )?,
            lookback_events: u64_field("lookback_events", def.lookback_events, 5_000)?,
            max_excerpt_chars: usize_field("max_excerpt_chars", def.max_excerpt_chars, 2_000)?,
            max_total_chars: usize_field("max_total_chars", def.max_total_chars, 16_384)?,
            skip_if_live_items_at_least: usize_field(
                "skip_if_live_items_at_least",
                def.skip_if_live_items_at_least,
                16,
            )?,
        })
    }
}

pub struct ConversationAnchorPluginConfig {
    pub store: Arc<Store>,
    pub config: ConversationAnchorConfig,
}

struct ConversationAnchorHandler {
    store: Arc<Store>,
    config: ConversationAnchorConfig,
}

impl ConversationAnchorHandler {
    fn source(&self) -> ContributionSource {
        ContributionSource {
            plugin_id: plugin_id(),
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            artifact_digest: None,
            kind: ContributionKind::Reminder,
        }
    }

    fn format_item(&self, item: &HistoryItem) -> Option<String> {
        match &item.kind {
            ItemKind::User => Some(format!(
                "  - [seq={} user] {}",
                item.at.seq,
                bounded_excerpt(&item.text, self.config.max_excerpt_chars)
            )),
            ItemKind::ToolCall { tool, status, .. } if tool.starts_with("send_") => Some(format!(
                "  - [seq={} outbound_reply status={status:?}] {}",
                item.at.seq,
                outbound_excerpt(&item.text, self.config.max_excerpt_chars)
            )),
            _ => None,
        }
    }

    fn build_anchor_text(&self, request: &ContextCollectRequest) -> anyhow::Result<Option<String>> {
        if self.config.max_conversations == 0
            || self.config.max_items_per_conversation == 0
            || self.config.max_total_chars < 120
        {
            return Ok(None);
        }
        let Some(compacted_through) = request.compacted_through else {
            return Ok(None);
        };
        let mut target_keys = Vec::new();
        let mut seen = BTreeSet::new();
        for ev in &request.selected_events {
            if let Some(key) = ev.conversation_key.as_deref()
                && seen.insert(key.to_owned())
            {
                target_keys.push(key.to_owned());
                if target_keys.len() >= self.config.max_conversations {
                    break;
                }
            }
        }
        if target_keys.is_empty() {
            return Ok(None);
        }

        let history = StoreHistory::new(
            Arc::clone(&self.store),
            request.scope_id,
            Arc::new(estimate_tokens),
        );

        // Count how many exchanges each target conversation already has in the
        // live uncompacted tail (excluding the freshly selected events of this
        // step), so we do not duplicate context that is already visible.
        let selected_raw_ids: BTreeSet<EntityId> =
            request.selected_events.iter().filter_map(|e| e.raw_event_id).collect();
        let mut live_counts: HashMap<String, usize> = HashMap::new();
        if let Some(leaf) = request.leaf_seq
            && leaf > compacted_through
        {
            let tail_from = compacted_through.saturating_add(1);
            let live_tail = history.read_range(tail_from, leaf)?;
            for item in &live_tail {
                if selected_raw_ids.contains(&item.at.event_id) {
                    continue;
                }
                if let Some(key) = item.conversation_key.as_deref()
                    && seen.contains(key)
                    && matches!(
                        &item.kind,
                        ItemKind::User | ItemKind::ToolCall { .. }
                    )
                {
                    *live_counts.entry(key.to_owned()).or_insert(0) += 1;
                }
            }
        }

        let need_anchor: Vec<String> = target_keys
            .into_iter()
            .filter(|key| {
                live_counts.get(key).copied().unwrap_or(0) < self.config.skip_if_live_items_at_least
            })
            .collect();
        if need_anchor.is_empty() {
            return Ok(None);
        }
        let need_set: BTreeSet<&str> = need_anchor.iter().map(String::as_str).collect();

        let scan_from = compacted_through.saturating_sub(self.config.lookback_events);
        let compacted = history.read_range(scan_from, compacted_through)?;

        let mut per_conv: HashMap<String, Vec<String>> = HashMap::new();
        for item in compacted.iter().rev() {
            let Some(key) = item.conversation_key.as_deref() else {
                continue;
            };
            if !need_set.contains(key) {
                continue;
            }
            let bucket = per_conv.entry(key.to_owned()).or_default();
            if bucket.len() >= self.config.max_items_per_conversation {
                continue;
            }
            if let Some(line) = self.format_item(item) {
                bucket.push(line);
            }
        }
        if per_conv.is_empty() {
            return Ok(None);
        }

        let mut text = format!(
            "[这个会话之前聊过的内容] 以下是窗口切分前的一段节选（seq <= {compacted_through}）。每一行的发言人只对应这一行，引用了谁、@ 了谁、在说谁要分清，别混成同一个人。最早露面的说法不一定就是源头或共识。想看完整原话，可以用 history.query 按 seq 或 event_id 查。"
        );
        let mut added_any = false;
        for key in &need_anchor {
            let Some(mut lines) = per_conv.remove(key) else {
                continue;
            };
            // Present chronologically (oldest -> newest) for natural reading.
            lines.reverse();
            let header = format!("\n- 会话 {}：", conversation_display_label(key));
            if text.chars().count() + header.chars().count() > self.config.max_total_chars {
                break;
            }
            text.push_str(&header);
            for line in lines {
                if text.chars().count() + line.chars().count() + 1 > self.config.max_total_chars {
                    break;
                }
                text.push('\n');
                text.push_str(&line);
                added_any = true;
            }
        }
        Ok(added_any.then_some(text))
    }
}

#[async_trait]
impl HookHandler for ConversationAnchorHandler {
    async fn handle(&self, payload: &HookPayload) -> anyhow::Result<HookResult> {
        let HookPayload::Custom { value, .. } = payload else {
            return Ok(HookResult::NoChange);
        };
        let request: ContextCollectRequest = serde_json::from_value(value.clone())?;
        let Some(text) = self.build_anchor_text(&request)? else {
            return Ok(HookResult::NoChange);
        };
        let bytes = ContributionPayload::seal(&text)?;
        let sealed = self.store.cas.seal_object(
            &bytes,
            "application/json",
            "context-contribution",
            "conversation-anchor",
            1,
        )?;
        let tokens = u64::from(estimate_tokens(&text));
        let now_ms = chrono::Utc::now().timestamp_millis();
        Ok(HookResult::Contribute {
            items: vec![ContextContribution {
                key: CONTRIBUTION_KEY.into(),
                slot: ContributionSlot::TransientReminder,
                source: self.source(),
                scope: scope_wide(request.scope_id),
                input_revision: format!(
                    "conversation-anchor:step-{}:window-{}",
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

pub struct ConversationAnchorPlugin;

impl Plugin for ConversationAnchorPlugin {
    type Config = ConversationAnchorPluginConfig;
    type Input = ConversationAnchorPluginConfig;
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
                    symbol: "conversation_anchor.context_collect".into(),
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
                deterministic: true,
            },
            Arc::new(ConversationAnchorHandler {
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
            .seal_object(b"anchor test fixture", "text/plain", "fixture", "raw", 1)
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
            software_generation: RuntimeGeneration("anchor-test".into()),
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
    async fn conversation_anchor_recovers_compacted_exchange_and_withdraws_cleanly() {
        let dir = std::env::temp_dir().join(format!("shenko-conv-anchor-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let head = init_test_subject(&store);
        let scope_id = EntityId(head.branch_id.0);

        let tool_name = shenko_types::tool::channel_send_tool_name("demo_chan", "demo_chan:acct1");
        let conv_a = format!("{tool_name}:group:alpha");
        let conv_b = format!("{tool_name}:group:beta");

        // Group alpha request + outbound reply before compaction cut.
        store
            .append_subject_raw_fact(
                &head,
                EntityId::new(),
                "user",
                &serde_json::json!({
                    "v": 1,
                    "text": "[用户A · 群 alpha] 请分析这份测试报告",
                    "inbox_event": {
                        "event_id": EntityId::new(),
                        "kind": "message",
                        "source": "demo_chan",
                        "payload": {
                            "provider": "demo_chan",
                            "account": "demo_chan:acct1",
                            "reply_target": { "kind": "group", "id": "alpha" }
                        }
                    }
                }),
            )
            .unwrap();
        store
            .append_subject_raw_fact(
                &head,
                EntityId::new(),
                "tool_call",
                &serde_json::json!({
                    "v": 1,
                    "call_id": "reply-alpha-1",
                    "tool": tool_name,
                    "text": r#"{"audience":"group","id":"alpha","reply_to_message_id":"report-1","text":"报告结论：第一部分与第二部分已完成分析。"}"#,
                }),
            )
            .unwrap();
        // Noisy burst in group beta.
        for i in 0..8 {
            store
                .append_subject_raw_fact(
                    &head,
                    EntityId::new(),
                    "user",
                    &serde_json::json!({
                        "v": 1,
                        "text": format!("[用户B · 群 beta] 闲聊消息 {i}"),
                        "inbox_event": {
                            "event_id": EntityId::new(),
                            "kind": "message",
                            "source": "demo_chan",
                            "payload": {
                                "provider": "demo_chan",
                                "account": "demo_chan:acct1",
                                "reply_target": { "kind": "group", "id": "beta" }
                            }
                        }
                    }),
                )
                .unwrap();
        }
        let leaf = store.branch_history_leaf_seq(scope_id).unwrap().unwrap() as u64;
        let compacted_through = 6_u64;

        let supervisor = Supervisor::new(RuntimeGeneration("anchor-test".into()));
        supervisor.publish_services().await.unwrap();
        let fiber = supervisor
            .spawn(
                ConversationAnchorPlugin,
                ConversationAnchorPluginConfig {
                    store: Arc::clone(&store),
                    config: ConversationAnchorConfig::default(),
                },
            )
            .await
            .unwrap();

        let make_request = |compacted: Option<u64>, conv: &str| ContextCollectRequest {
            agent_id: head.agent_id,
            scope_id,
            step_no: 20,
            window_id: EntityId::new(),
            window_generation: 2,
            window_covers_through: compacted,
            compacted_through: compacted,
            leaf_seq: Some(leaf),
            selected_events: vec![SelectedEventSummary {
                event_id: EntityId::new(),
                raw_event_id: None,
                source: "demo_chan".into(),
                conversation_key: Some(conv.to_string()),
                text_preview: "[用户A · 群 alpha] 我的报告呢".into(),
                attached: Vec::new(), sender: None,
            }],
        };

        // Uncompacted window emits nothing.
        let uncompacted = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(make_request(None, &conv_a)).unwrap(),
            })
            .await;
        assert!(uncompacted.contributions.is_empty());

        // Compacted window recovers group:alpha's request + outbound reply.
        let compacted = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(make_request(Some(compacted_through), &conv_a)).unwrap(),
            })
            .await;
        assert_eq!(compacted.contributions.len(), 1);
        let bytes = store
            .cas
            .read_object(&compacted.contributions[0].data.digest)
            .unwrap();
        let text = ContributionPayload::read(&bytes).unwrap();
        assert!(text.contains("group:alpha") && text.contains("请分析这份测试报告") && text.contains("报告结论"), "{text}");
        assert!(text.contains("reply_to_message_id=report-1"), "{text}");
        assert!(!text.contains("闲聊消息"), "unrelated group chatter must not leak into group alpha anchor: {text}");

        // Group beta already has >=2 messages in the live tail (>6), so it skips anchoring.
        let live_beta = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(make_request(Some(compacted_through), &conv_b)).unwrap(),
            })
            .await;
        assert!(live_beta.contributions.is_empty());

        // A burst of two fresh messages is not two prior turns. Compare
        // against the actual staged row identities, not their inbox UUIDs.
        let (_, step) = store.load_subject(head.agent_id).unwrap();
        let inputs = ["甲", "乙"].map(|sender| {
            let id = EntityId::new();
            shenko_store::SubjectHistoryInput {
                event_id: id,
                event_type: "user".into(),
                data: serde_json::json!({
                    "v":1, "text":format!("{sender}：报告呢"),
                    "inbox_event":{"event_id":id,"kind":"message","source":"demo_chan","payload":{
                        "provider":"demo_chan", "account":"demo_chan:acct1",
                        "reply_target":{"kind":"group","id":"alpha"}
                    }}
                }),
            }
        });
        let staged = store.stage_subject_inputs(&head, &step, &inputs).unwrap();
        let mut burst = make_request(Some(compacted_through), &conv_a);
        burst.leaf_seq = Some(staged.last().unwrap().seq as u64);
        let anchor = ConversationAnchorHandler {
            store: Arc::clone(&store),
            config: ConversationAnchorConfig::default(),
        };
        // Both count as prior turns when a different input is selected.
        assert!(anchor.build_anchor_text(&burst).unwrap().is_none());
        burst.selected_events = inputs.iter().zip(staged).map(|(input, row)| {
            assert_ne!(input.event_id, row.event_id);
            SelectedEventSummary {
                event_id: input.event_id,
                raw_event_id: Some(row.event_id),
                source: "demo_chan".into(),
                conversation_key: Some(conv_a.clone()),
                text_preview: row.data,
                attached: Vec::new(), sender: None,
            }
        }).collect();
        assert_eq!(anchor.build_anchor_text(&burst).unwrap().as_deref(), Some(text.as_str()));

        // Disposing the plugin fiber withdraws the hook cleanly.
        fiber.dispose().await.unwrap();
        let after_dispose = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(make_request(Some(compacted_through), &conv_a)).unwrap(),
            })
            .await;
        assert!(after_dispose.contributions.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
