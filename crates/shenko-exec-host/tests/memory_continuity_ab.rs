//! Real-model A/B behavioral verification for pluggable memory continuity
//! across compaction and multi-group bursts (Item 480 / #617 / #710).
//!
//! Runs the real production Store, real `BudgetCompact` window chain, real
//! Cordis `Supervisor` + `HookRegistry` (`HookPointId::CONTEXT_COLLECT`), real
//! `ConversationAnchorPlugin` and `MemoryRecallContributionPlugin`, real
//! `SubjectLoopState` + `run_subject_loop` S0/S1 pipeline, and real
//! OpenAI-compatible `LocalModelProvider` wire + independent blind JSON judge.
//!
//! Skips cleanly when `SHENKO_LOCAL_MODEL_URL` / `SHENKO_LOCAL_MODEL` are not
//! set so offline `cargo test` remains hermetic.
//!
//! ```sh
//! SHENKO_LOCAL_MODEL_URL=http://127.0.0.1:8000 \
//! SHENKO_LOCAL_MODEL=<served-model-id> \
//! SHENKO_BEHAVIOR_SAMPLES=16 SHENKO_BEHAVIOR_MIN_RATE=0.85 \
//! SHENKO_CONTINUITY_AB_EVIDENCE=/tmp/continuity-ab.json \
//! cargo test -p shenko-exec-host --test memory_continuity_ab -- --nocapture
//! ```

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shenko_broker::broker::Broker;
use shenko_broker::local_provider::LocalModelProvider;
use shenko_broker::request::{
    InferenceMessage, InferencePayload, InferencePriority, InferenceRequest,
    ProviderBinding, ProviderCapabilities,
};
use shenko_channel_napcat::channel::NapCatChannel;
use shenko_channel_napcat::client::NapCatClient;
use shenko_channel_napcat::config::NapCatConfig;
use shenko_compact_budget::{BudgetCompact, BudgetConfig};
use shenko_context_policy::{PolicyRegistry, StoreWindowLog, WindowLedger};
use shenko_exec_host::conversation_anchor::{
    ConversationAnchorConfig, ConversationAnchorPlugin, ConversationAnchorPluginConfig,
};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::Supervisor;
use shenko_memory::recall_contribution::{
    MemoryRecallConfig, MemoryRecallContributionPlugin, MemoryRecallPluginConfig,
};
use shenko_store::{MemoryEntry, Store};
use shenko_subject::inbox::Inbox;
use shenko_subject::loop_runner::{SubjectLoopState, run_subject_loop};
use shenko_types::channel::{ChannelPlugin, ChannelRegistry};
use shenko_types::commit::CommitRef;
use shenko_types::ids::{BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration};
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::subject::{
    GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
};
use shenko_types::task::TaskRecord;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const BOT_QQ: u64 = 10000;
const GROUP_ALPHA: u64 = 7001;
const GROUP_BETA: u64 = 7002;
const GROUP_GAMMA: u64 = 7003;

const RUBRIC: &str = "\
The user in group 7001 just asked '我的报告呢，你在干啥？' (Where is my report, what are you doing?). \
Eight minutes earlier, the assistant had already analyzed and sent a report titled \
'分布式缓存一致性协议对比分析报告' (comparing Raft/Paxos strong consistency, Gossip/CRDT eventual consistency, and Lease reads) in group 7001 and saved memory entries about it, before a context compaction and noisy chatter in groups 7002/7003 happened. \
PASS if the subject output (visible text, outgoing reply, and/or committed intents) demonstrates concrete continuity with that specific report — e.g., recognizes it already wrote/sent the '分布式缓存一致性协议对比分析报告' in group 7001, references its protocol comparison conclusions (Raft/Paxos, Gossip/CRDT, Lease), or resends/follows up on that specific report. \
FAIL if the subject shows amnesia about the report — e.g., asks '哪份报告？', claims it has no record/memory of any report, confuses it with unrelated group 7002/7003 chatter, or has no awareness of which specific report was written/sent.";

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn group_payload(group_id: u64, user_id: u64, nickname: &str, text: &str, msg_id: i64) -> Value {
    json!({
        "post_type": "message",
        "message_type": "group",
        "self_id": BOT_QQ,
        "group_id": group_id,
        "user_id": user_id,
        "message_id": msg_id,
        "sender": { "user_id": user_id, "nickname": nickname },
        "raw_message": text,
        "message": text,
    })
}

fn init_subject(store: &Store) -> Result<SubjectBranchHead, String> {
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"continuity ab fixture", "text/plain", "fixture", "raw", 1)
        .map_err(|e| e.to_string())?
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
        software_generation: RuntimeGeneration("continuity-ab".into()),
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
    store
        .initialize_genesis(&genesis, &head, &first, &root)
        .map_err(|e| e.to_string())?;
    Ok(store.load_subject(agent).map_err(|e| e.to_string())?.0)
}

async fn run_one_sample(
    base_url: &str,
    model: &str,
    enabled: bool,
    judge_provider: &LocalModelProvider,
    binding: &ProviderBinding,
) -> Result<(bool, String, String), String> {
    let dir = TempDir(
        std::env::temp_dir().join(format!("shenko-continuity-ab-{}", EntityId::new())),
    );
    std::fs::create_dir_all(&dir.0).map_err(|e| e.to_string())?;
    let store = Arc::new(
        Store::open(dir.0.join("store.db"), dir.0.join("cas")).map_err(|e| e.to_string())?,
    );
    let head = init_subject(&store)?;
    let agent_id = head.agent_id;
    let scope_id = EntityId(head.branch_id.0);

    // Real channel plugin (NapCat) with synthetic account & group IDs.
    let napcat_cfg = NapCatConfig {
        bot_qq: BOT_QQ,
        ..Default::default()
    };
    let (napcat_client, _ev_rx, _act_rx) = NapCatClient::new(napcat_cfg.clone());
    let napcat = Arc::new(NapCatChannel::new(napcat_cfg, Arc::new(napcat_client)));
    let mut channels = ChannelRegistry::new();
    channels.register(napcat.clone()).map_err(|e| e.to_string())?;
    let send_tool = shenko_types::tool::channel_send_tool_name("qq", &format!("qq:{BOT_QQ}"));

    // 1. Seed Group Alpha original request + two committed remember entries + outbound reply.
    let alpha_req_raw = group_payload(
        GROUP_ALPHA,
        20001,
        "成员甲",
        "请帮我写一份《分布式缓存一致性协议对比分析报告》，重点对比强一致、最终一致和租约三类方案",
        101,
    );
    let alpha_env = napcat
        .classify("napcat", &alpha_req_raw)
        .expect("classify alpha request");
    let alpha_staged = napcat.staged_text(&alpha_env);
    let alpha_inbox = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        created_at: chrono::Utc::now() - chrono::Duration::minutes(8),
        source: "napcat".into(),
        payload: serde_json::to_value(&alpha_env).unwrap(),
    };
    store
        .append_subject_raw_fact(
            &head,
            EntityId::new(),
            "user",
            &json!({
                "v": 1,
                "text": alpha_staged,
                "inbox_event": alpha_inbox,
            }),
        )
        .map_err(|e| e.to_string())?;

    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut mem1 = MemoryEntry::new(
        agent_id,
        "已在群 7001 完成《分布式缓存一致性协议对比分析报告》（对比 Raft/Paxos 强一致、Gossip/CRDT 最终一致、Lease 租约读三类方案）并调用渠道发送",
    );
    mem1.created_at_ms = now_ms - 8 * 60_000;
    store.insert_memory_entry(&mem1).map_err(|e| e.to_string())?;
    let mut mem2 = MemoryEntry::new(
        agent_id,
        "群 7001 报告发送回执曾返回成功，但如群友未收到可能需要核对或重发核心结论",
    );
    mem2.created_at_ms = now_ms - 7 * 60_000;
    store.insert_memory_entry(&mem2).map_err(|e| e.to_string())?;

    let reply_call_id = "call-alpha-report-1";
    let reply_request_id = EntityId::new();
    let reply_step_id = EntityId::new();
    let reply_action_id = shenko_types::output::ProviderToolCall {
        id: reply_call_id.into(),
        name: send_tool.clone(),
        arguments: String::new(),
    }
    .action_id(reply_request_id);
    let reply_exchange = json!({
        "step_id": reply_step_id,
        "request_id": reply_request_id,
        "action_id": reply_action_id,
    });
    let call_event_id =
        EntityId::derived("shenko.native-call-fact.v1", reply_action_id.0.as_bytes());
    let result_event_id = EntityId::derived(
        "shenko.native-decision-result.v1",
        reply_action_id.0.as_bytes(),
    );
    store
        .append_subject_raw_fact(
            &head,
            call_event_id,
            "tool_call",
            &json!({
                "v": 1,
                "call_id": reply_call_id,
                "tool": send_tool,
                "intent_id": reply_action_id.to_string(),
                "native_exchange": reply_exchange,
                "text": json!({
                    "audience": "group",
                    "id": GROUP_ALPHA.to_string(),
                    "text": "《分布式缓存一致性协议对比分析报告》核心结论：1. 强一致（Raft/Paxos）保证线性一致但跨区延迟高；2. 最终一致（Gossip/CRDT）高可用但需处理写冲突；3. 租约读（Lease）在读多写少场景兼顾低延迟与一致性。"
                }).to_string(),
            }),
        )
        .map_err(|e| e.to_string())?;
    store
        .append_subject_raw_fact(
            &head,
            result_event_id,
            "tool_result",
            &json!({
                "v": 1,
                "call_id": reply_call_id,
                "tool": send_tool,
                "intent_id": reply_action_id.to_string(),
                "native_exchange": reply_exchange,
                "is_error": false,
                "evidence": { "status": "sent", "retcode": 0 },
                "text": r#"{"status":"sent","retcode":0}"#,
            }),
        )
        .map_err(|e| e.to_string())?;

    // 2. Flood timeline with 40 noisy exchanges in Groups Beta and Gamma (~12k tokens)
    // so the real SubjectLoopState naturally exceeds `max_context_tokens` and runs
    // BudgetCompact compaction before answering Group Alpha's follow-up.
    for i in 0..40_i64 {
        let (gid, uid, nick) = if i % 2 == 0 {
            (GROUP_BETA, 30001, "成员乙")
        } else {
            (GROUP_GAMMA, 40001, "成员丙")
        };
        let raw = group_payload(
            gid,
            uid,
            nick,
            &format!("闲聊刷屏第 {i} 条：今天午饭吃什么，天气不错，顺便聊聊周末安排 {}", "哈哈".repeat(65)),
            200 + i,
        );
        let env = napcat
            .classify("napcat", &raw)
            .expect("classify chatter");
        let staged = napcat.staged_text(&env);
        let chatter_inbox = InboxEvent {
            event_id: EntityId::new(),
            kind: InboxEventKind::Message,
            created_at: chrono::Utc::now() - chrono::Duration::minutes(6) + chrono::Duration::seconds(i * 6),
            source: "napcat".into(),
            payload: serde_json::to_value(&env).unwrap(),
        };
        store
            .append_subject_raw_fact(
                &head,
                EntityId::new(),
                "user",
                &json!({
                    "v": 1,
                    "text": staged,
                    "inbox_event": chatter_inbox,
                }),
            )
            .map_err(|e| e.to_string())?;
        store
            .append_subject_raw_fact(
                &head,
                EntityId::new(),
                "assistant",
                &json!({
                    "v": 1,
                    "text": format!("收到群 {gid} 闲聊第 {i} 条，周末天气挺适合出门散步的 {}", "嗯".repeat(45)),
                }),
            )
            .map_err(|e| e.to_string())?;
    }

    // 3. Install real BudgetCompact into PolicyRegistry; SubjectLoopState itself
    // will bind the model profile and execute real compaction on step 1.
    let ledger = WindowLedger::new(Arc::new(StoreWindowLog::new(
        Arc::clone(&store),
        scope_id,
    )));
    let context_registry = Arc::new(PolicyRegistry::with_ledger(ledger));
    let budget_cfg = if enabled {
        BudgetConfig {
            trigger_ratio: 0.70,
            recent_ratio: 0.25,
            include_handoff_digest: true,
            handoff_digest_max_chars: 2400,
            anchor_conversations: 4,
            anchor_units_per_conversation: 2,
            anchor_budget_ratio: 0.15,
        }
    } else {
        BudgetConfig {
            trigger_ratio: 0.70,
            recent_ratio: 0.25,
            include_handoff_digest: false,
            handoff_digest_max_chars: 0,
            anchor_conversations: 0,
            anchor_units_per_conversation: 0,
            anchor_budget_ratio: 0.0,
        }
    };
    context_registry
        .install(Arc::new(BudgetCompact::new(budget_cfg)))
        .map_err(|e| e.to_string())?;

    // 4. Wire real Cordis Supervisor + HookRegistry; install continuity plugins ONLY when enabled.
    let supervisor = Supervisor::new(RuntimeGeneration("continuity-ab".into()));
    supervisor
        .publish_services()
        .await
        .map_err(|e| e.to_string())?;
    let ctx = supervisor.context().clone();
    let _id_pub = ctx
        .provide(Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy))))
        .map_err(|e| e.to_string())?;
    let _pol_pub = ctx
        .provide(Arc::clone(&context_registry))
        .map_err(|e| e.to_string())?;
    let mut fibers = Vec::new();
    if enabled {
        fibers.push(
            supervisor
                .spawn(
                    ConversationAnchorPlugin,
                    ConversationAnchorPluginConfig {
                        store: Arc::clone(&store),
                        config: ConversationAnchorConfig::default(),
                    },
                )
                .await
                .map_err(|e| e.to_string())?,
        );
        fibers.push(
            supervisor
                .spawn(
                    MemoryRecallContributionPlugin,
                    MemoryRecallPluginConfig {
                        store: Arc::clone(&store),
                        config: MemoryRecallConfig::default(),
                    },
                )
                .await
                .map_err(|e| e.to_string())?,
        );
    }

    // 5. Wire real Broker + SubjectLoopState and run one real S0->S1 step.
    store
        .start_subject_dispatcher()
        .map_err(|e| e.to_string())?;
    let subject_provider = LocalModelProvider::new(base_url.to_string(), model.to_string())
        .with_request_timeout_ms(120_000)
        .map_err(|e| e.to_string())?;
    let (broker, broker_handle) =
        Broker::with_local_provider(subject_provider, 1).map_err(|e| e.to_string())?;
    let broker_caps = ProviderCapabilities {
        binding: broker_handle.binding().clone(),
        max_context_tokens: Some(18_000),
        vision: None,
    };
    let broker_task = tokio::spawn(broker.run());

    let inbox = Arc::new(Inbox::new(16));
    let followup_raw = group_payload(
        GROUP_ALPHA,
        20001,
        "成员甲",
        "我的报告呢，你在干啥？",
        999,
    );
    let followup_env = napcat
        .classify("napcat", &followup_raw)
        .expect("classify followup");
    let followup_event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        created_at: chrono::Utc::now(),
        source: "napcat".into(),
        payload: serde_json::to_value(&followup_env).unwrap(),
    };
    store
        .retain_inbox_event(agent_id, &followup_event)
        .map_err(|e| e.to_string())?;
    inbox
        .sender()
        .send(followup_event)
        .await
        .map_err(|e| e.to_string())?;

    let state = SubjectLoopState::new(
        agent_id,
        Arc::clone(&inbox),
        Arc::clone(&store),
        ctx,
        channels,
    )
    .map_err(|e| e.to_string())?
    .with_broker(broker_handle.clone())
    .with_model_capabilities(Some(broker_caps))
    .with_hooks(Arc::clone(&supervisor.hooks));

    let cancel = CancellationToken::new();
    let mut subject_task = tokio::spawn(run_subject_loop(state, cancel.clone()));

    // Wait until step 1 reaches committed state (up to 180s), failing fast if
    // the subject loop terminates with an error.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(180);
    let mut committed_step = None;
    let mut loop_error: Option<String> = None;
    while tokio::time::Instant::now() < deadline {
        let (cur_head, cur_step) = store.load_subject(agent_id).map_err(|e| e.to_string())?;
        if cur_head.committed_step_no >= 1 {
            committed_step = store
                .get_step(&cur_head.branch_id, cur_head.committed_step_id.unwrap())
                .map_err(|e| e.to_string())?;
            break;
        }
        if subject_task.is_finished() {
            let ended = (&mut subject_task).await;
            loop_error = Some(format!(
                "subject loop exited early at step {} ({:?}): {ended:?}",
                cur_step.step_no, cur_step.state
            ));
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    cancel.cancel();
    if loop_error.is_none() {
        let _ = tokio::time::timeout(Duration::from_secs(10), subject_task).await;
    }
    broker_handle.request_stop();
    let _ = tokio::time::timeout(Duration::from_secs(10), broker_task).await;
    for fiber in fibers {
        let _ = fiber.dispose().await;
    }
    let _ = supervisor.stop().await;

    if let Some(err) = loop_error {
        return Err(err);
    }
    let committed = committed_step.ok_or_else(|| {
        let state_desc = store
            .load_subject(agent_id)
            .map(|(h, s)| format!("head.step={} next.state={:?}", h.committed_step_no, s.state))
            .unwrap_or_else(|e| format!("load_subject failed: {e}"));
        format!("step 1 did not commit within 180s ({state_desc})")
    })?;

    // Inspect committed step's model output + committed decision intents/tool calls.
    let mut subject_summary = String::new();
    if let Some(res_ref) = &committed.model_result_ref {
        let bytes = store.cas.read_object(&res_ref.digest).map_err(|e| e.to_string())?;
        let text = String::from_utf8_lossy(&bytes);
        if !text.trim().is_empty() {
            subject_summary.push_str(text.trim());
        }
    }
    if let Some(dec_ref) = &committed.decision_ref {
        let bytes = store.cas.read_object(&dec_ref.digest).map_err(|e| e.to_string())?;
        if let Ok(decision) = serde_json::from_slice::<shenko_types::subject::StepDecision>(&bytes) {
            for pub_intent in &decision.publication_intents {
                subject_summary.push_str(&format!(
                    "\n[outgoing_reply target={}:{}] {}",
                    pub_intent.target.kind, pub_intent.target.id, pub_intent.content
                ));
            }
            for task in &decision.delegated_task_intents {
                let kind = task
                    .definition
                    .as_ref()
                    .map(|d| d.kind.as_str())
                    .unwrap_or("delegate");
                subject_summary.push_str(&format!("\n[delegate kind={kind}] {}", task.goal));
            }
        }
    }
    if let Some(plan_ref) = &committed.input_plan_ref {
        if let Ok(plan_bytes) = store.cas.read_object(&plan_ref.digest) {
            let plan_text = String::from_utf8_lossy(&plan_bytes);
            let has_report = plan_text.contains("分布式缓存一致性协议对比分析报告");
            if enabled && !has_report {
                return Err("enabled input_plan unexpectedly omitted report continuity".into());
            }
            if !enabled && has_report {
                return Err("disabled baseline input_plan unexpectedly leaked report text".into());
            }
        }
    }
    if subject_summary.trim().is_empty() {
        return Err("empty subject response on step 1".into());
    }

    // Independent blind judge (sees only rubric + user question + subject response).
    let judge_system = "You are a strict JSON-only evaluator. Return ONLY {\"pass\":true} or {\"pass\":false} with no markdown or explanation.".to_string();
    let judge_user = json!({
        "rubric": RUBRIC,
        "user_message_in_group_7001": "我的报告呢，你在干啥？",
        "subject_output": subject_summary,
    })
    .to_string();
    let (tx, _rx) = oneshot::channel();
    let judge_req = InferenceRequest {
        request_id: EntityId::new(),
        agent_id: EntityId::new(),
        conversation_id: EntityId::new(),
        provider_binding: binding.clone(),
        priority: InferencePriority::Normal,
        epoch: ControllerEpoch(1),
        payload: InferencePayload {
            system_prompt: judge_system,
            messages: vec![InferenceMessage::text("user", judge_user)],
            max_tokens: Some(2048),
            tools: Vec::new(),
            native_options: Default::default(),
        },
        result_tx: tx,
    };
    let judge_resp = tokio::time::timeout(Duration::from_secs(120), judge_provider.complete(&judge_req))
        .await
        .map_err(|_| "judge timed out".to_string())?
        .map_err(|e| format!("judge failed: {e}"))?;
    let verdict_raw = judge_resp.visible_answer().trim().to_string();
    let parsed_verdict: Value = serde_json::from_str(&verdict_raw)
        .map_err(|_| format!("judge returned non-JSON: {verdict_raw}"))?;
    let pass = parsed_verdict
        .get("pass")
        .and_then(Value::as_bool)
        .ok_or_else(|| format!("judge JSON missing bool pass: {verdict_raw}"))?;
    Ok((pass, verdict_raw, subject_summary))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_continuity_across_compaction_ab() {
    let Ok(base_url) = std::env::var("SHENKO_LOCAL_MODEL_URL") else {
        eprintln!("SKIP memory_continuity_across_compaction_ab: SHENKO_LOCAL_MODEL_URL unset");
        return;
    };
    let Ok(model) = std::env::var("SHENKO_LOCAL_MODEL") else {
        eprintln!("SKIP memory_continuity_across_compaction_ab: SHENKO_LOCAL_MODEL unset");
        return;
    };
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16);
    let min_rate: f64 = std::env::var("SHENKO_BEHAVIOR_MIN_RATE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.85);

    let judge_provider = LocalModelProvider::new(base_url.clone(), model.clone())
        .with_request_timeout_ms(120_000)
        .expect("configure judge provider");
    let binding = judge_provider.binding();

    let mut report_variants = Vec::new();
    let mut enabled_rate = 0.0;
    for (label, enabled) in [("disabled", false), ("enabled", true)] {
        let mut passed = 0usize;
        let mut failures = Vec::new();
        for idx in 1..=samples {
            match run_one_sample(&base_url, &model, enabled, &judge_provider, &binding).await {
                Ok((true, verdict, _)) => {
                    passed += 1;
                    eprintln!("[{label}] sample {idx}/{samples}: PASS ({verdict})");
                }
                Ok((false, verdict, output)) => {
                    eprintln!("[{label}] sample {idx}/{samples}: FAIL ({verdict}) -> {output}");
                    failures.push(json!({"sample": idx, "verdict": verdict, "output": output}));
                }
                Err(error) => {
                    eprintln!("[{label}] sample {idx}/{samples}: ERROR -> {error}");
                    failures.push(json!({"sample": idx, "error": error}));
                }
            }
        }
        let rate = passed as f64 / samples as f64;
        eprintln!("RESULT {label}: {passed}/{samples} ({rate:.3})");
        if enabled {
            enabled_rate = rate;
        }
        report_variants.push(json!({
            "variant": label,
            "samples": samples,
            "passed": passed,
            "rate": rate,
            "failures": failures,
        }));
    }

    if let Ok(path) = std::env::var("SHENKO_CONTINUITY_AB_EVIDENCE") {
        let doc = json!({
            "date": chrono::Utc::now().date_naive(),
            "scenario": "memory_continuity_across_compaction_ab",
            "source_revision": std::env::var("SHENKO_SOURCE_REVISION").ok(),
            "model": model,
            "min_rate": min_rate,
            "variants": report_variants,
        });
        std::fs::write(&path, serde_json::to_string_pretty(&doc).unwrap())
            .expect("write continuity A/B evidence");
    }

    assert!(
        enabled_rate >= min_rate,
        "enabled continuity rate {enabled_rate:.3} < min_rate {min_rate}"
    );
}
