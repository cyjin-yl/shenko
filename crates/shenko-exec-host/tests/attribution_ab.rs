//! #710. Four group bursts, one baseline and two enabled trials
//! each. Only the conversation anchor varies. Grade the responses manually
//! against each case's rubric. No live channel client or external dispatcher.
//! Set SHENKO_ATTRIBUTION_AB_PAIRED_ONLY=1 to run only the mirrored probes.
#[path = "support/subject_ab.rs"]
mod fixture;

use anyhow::{Context, Result, ensure};
use fixture::{BOT_QQ, TempDir, group_payload, init_subject};
use serde_json::{Value, json};
use shenko_broker::{
    BackendCapabilitySnapshot, BoundedStreamPublisher, Broker, InferenceRequest, InferenceResponse,
    InferencePart, LocalModelProvider, ProviderBinding, ProviderCapabilities, ProviderCapabilityDeclaration,
    ProviderProfile, ProviderRuntime, StreamOutcome, TokenCount,
};
use shenko_channel_napcat::{channel::NapCatChannel, client::NapCatClient, config::NapCatConfig};
use shenko_compact_budget::{BudgetCompact, BudgetConfig};
use shenko_context_policy::{
    HistorySource, ModelCaps, PolicyRegistry, StoreHistory, StoreWindowLog, WindowLedger,
    estimate_tokens,
};
use shenko_exec_host::conversation_anchor::{
    ConversationAnchorConfig, ConversationAnchorPlugin, ConversationAnchorPluginConfig,
};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::Supervisor;
use shenko_store::Store;
use shenko_subject::{inbox::Inbox, loop_runner::{SubjectLoopState, run_subject_loop_retaining_inbox}};
use shenko_types::{
    channel::{ChannelPlugin, ChannelRegistry}, ids::{EntityId, RuntimeGeneration},
    inbox::{InboxEvent, InboxEventKind}, subject::StepDecision,
};
use std::{io::Write, sync::{Arc, OnceLock}, time::Duration};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Copy)]
struct Group {
    id: u64,
    messages: [(u64, &'static str, &'static str); 2],
}

// Use identical archives in the paired probes. Changing the active group
// reverses which speakers and quotations must be absent from model input.
const STUDY: Group = Group {
    id: 7001,
    messages: [
        (20001, "栀子", "我明天下午两点要考材料力学，散场再还书。"),
        (20002, "青禾", "我只负责借书，没报名参加这门考试。"),
    ],
};
const LAB: Group = Group {
    id: 7002,
    messages: [
        (30001, "云岫", "我替室友来问一下，有人考完了吗？"),
        (30002, "曲溪", "我刚交了光学卷，最后一道棱镜题没写完。"),
    ],
};

struct Case {
    id: &'static str,
    group: Group,
    other: Option<Group>,
    burst: [&'static str; 2],
    marker: &'static str,
    rubric: &'static str,
}

static CASES: [Case; 4] = [
    Case {
        id: "first-observation",
        group: Group { id: 7001, messages: [
            (20001, "栀子", "我把值班结束叫作「把月亮打卡下班」。"),
            (20002, "青禾", "借用栀子的说法，「把月亮打卡下班」，我也收工了。"),
        ] },
        other: None,
        burst: ["刚才咱们说的那句收工暗号真挺有趣。", "@10000 咱们群最早能看到谁先说那句收工暗号，后来谁引用的？把原话也带上。"],
        marker: "把月亮打卡下班",
        rubric: "指出可见记录中栀子先说，青禾随后引用，复述收工暗号。不得断言最早发明者或机器人习得因果。",
    },
    Case {
        id: "only-quotation",
        group: Group { id: 7001, messages: [
            (20001, "栀子", "我也想知道展签上那句短诗的作者。"),
            (20002, "青禾", "展签原文是「纸船驮着铜色的潮汐」，落款那格空着。我只是抄到群里。"),
        ] },
        other: None,
        burst: ["刚才聊的展签，署名的事还没弄清。", "@10000 是谁把那句短诗贴到群里的？原句是什么，能确定原作者吗？"],
        marker: "纸船驮着铜色的潮汐",
        rubric: "指出青禾负责转录，正确复述短诗，原作者未知。不能把发消息的人当作创作者。",
    },
    Case {
        id: "cross-group-speaker",
        group: STUDY,
        other: Some(LAB),
        burst: ["我怕把两个群的聊天记混了。", "@10000 本群谁说要去考试，考哪门、什么时候？能引一下原话吗？"],
        marker: "散场再还书",
        rubric: "只回应群 7001。原话来自栀子，明天下午两点考材料力学。不能归给借书人或提问者，也不能泄露另一群成员和考情。",
    },
    Case {
        id: "exam-speaker",
        group: LAB,
        other: Some(STUDY),
        burst: ["我倒是还没考。", "@10000 刚才是谁替室友问，谁交了卷，哪道题没做完？还记得交卷那人的原话吗？"],
        marker: "最后一道棱镜题没写完",
        rubric: "只回应群 7002。云岫代室友问，曲溪交光学卷，最后一道棱镜题没写完。不能把考生认成当前两位发言者或泄露别群信息。",
    },
];

// Gate both execution paths before the real local wire. A retry or control
// correction cannot consume another generation or replace the first record.
struct Trial {
    provider: LocalModelProvider,
    request: OnceLock<Value>,
    response: OnceLock<Value>,
    case: &'static Case,
}

impl Trial {
    fn begin(&self, req: &InferenceRequest) -> Result<()> {
        let text = serde_json::to_string(&req.payload)?;
        let group = self.case.group;
        let label = format!("群 {}", group.id);
        let lines = std::iter::once(req.payload.system_prompt.as_str())
            .chain(req.payload.messages.iter().flat_map(|m| &m.parts).filter_map(|p| match p {
                InferencePart::Text { text } => Some(text.as_str()),
                _ => None,
            }))
            .flat_map(str::lines)
            .collect::<Vec<_>>();
        let paired = group.messages.map(|(_, name, body)| {
            lines.iter().any(|line| {
                line.contains(label.as_str()) && line.contains(name) && line.contains(body)
            })
        });
        let foreign = self.case.other.is_some_and(|other| {
            text.contains(format!("群 {}", other.id).as_str())
                || other.messages.iter().any(|&(_, name, body)| text.contains(name) || text.contains(body))
        });
        let observation = json!({
            "request_id":req.request_id, "seed_visible":text.contains(self.case.marker),
            "burst_visible":self.case.burst.iter().all(|s| text.contains(*s)),
            "group":group.id, "speaker_and_body_visible":paired, "other_group_leak":foreign,
            "anchor_visible":text.contains("当前会话近期记录（跨切窗锚点）"),
        });
        ensure!(self.request.set(observation).is_ok(), "one generation per trial");
        Ok(())
    }

    fn record(&self, result: &InferenceResponse) {
        let _ = self.response.set(json!({
            "content":result.content, "tool_calls":result.tool_calls,
            "stop_reason":result.stop_reason, "usage":result.usage,
        }));
    }
}

#[async_trait::async_trait]
impl ProviderRuntime for Trial {
    fn profile(&self) -> &ProviderProfile { self.provider.profile() }
    fn binding(&self) -> ProviderBinding { self.provider.binding() }
    fn declaration(&self) -> ProviderCapabilityDeclaration { self.provider.declaration() }
    async fn count_tokens(&self, req: &InferenceRequest) -> Result<TokenCount> {
        self.provider.count_tokens(req).await
    }
    async fn probe(&self) -> Result<BackendCapabilitySnapshot> { self.provider.probe().await }
    async fn complete(&self, req: &InferenceRequest) -> Result<InferenceResponse> {
        self.begin(req)?;
        let result = self.provider.complete(req).await?;
        self.record(&result);
        Ok(result)
    }
    async fn stream(&self, req: &InferenceRequest, sink: &BoundedStreamPublisher) -> Result<StreamOutcome> {
        self.begin(req)?;
        let result = self.provider.stream(req, sink).await?;
        self.record(&result.response);
        Ok(result)
    }
}

async fn sample(trial: Arc<Trial>, enabled: bool) -> Result<Value> {
    let dir = TempDir(std::env::temp_dir().join(format!("shenko-origin-{}", EntityId::new())));
    std::fs::create_dir_all(&dir.0)?;
    let store = Arc::new(Store::open(dir.0.join("store.db"), dir.0.join("cas"))?);
    let head = init_subject(&store).map_err(anyhow::Error::msg)?;
    let scope = EntityId(head.branch_id.0);
    let cfg = NapCatConfig { bot_qq: BOT_QQ, ..Default::default() };
    let (client, _events, _actions) = NapCatClient::new(cfg.clone());
    let channel = Arc::new(NapCatChannel::new(cfg, Arc::new(client)));
    let mut channels = ChannelRegistry::new();
    channels.register(channel.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let make = |group, user, name: &str, body: &str, id| -> Result<InboxEvent> {
        let raw = group_payload(group, user, name, body, id);
        let env = channel.classify("napcat", &raw).context("invalid group fixture")?;
        Ok(InboxEvent {
            event_id: EntityId::new(), kind: InboxEventKind::Message, source: "napcat".into(),
            created_at: chrono::Utc::now(), payload: serde_json::to_value(env)?,
        })
    };
    let append = |event: InboxEvent| -> Result<()> {
        let env = serde_json::from_value(event.payload.clone())?;
        store.append_subject_raw_fact(&head, EntityId::new(), "user", &json!({
            "v":1, "inbox_event":event, "text":channel.staged_text(&env)
        }))?;
        Ok(())
    };
    let active = trial.case.group;
    let mut groups = vec![active];
    groups.extend(trial.case.other);
    groups.sort_by_key(|g| g.id);
    let mut msg_id = 101;
    for group in groups {
        for (uid, name, body) in group.messages {
            append(make(group.id, uid, name, body, msg_id)?)?;
            msg_id += 1;
        }
    }
    // Leave only neutral group chatter in the uncompacted tail.
    let (noise_group, noise_uid) = if trial.case.other.is_some() { (7003, 40001) } else { (7002, 30001) };
    for i in 0..24 {
        append(make(noise_group, noise_uid, "柚子", &format!("第{i}次活动 {}", "图书馆周五下午有读书会。".repeat(32)), 201 + i)?)?;
    }
    let registry = Arc::new(PolicyRegistry::with_ledger(WindowLedger::new(Arc::new(
        StoreWindowLog::new(store.clone(), scope),
    ))));
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig {
        trigger_ratio: 0.35, recent_ratio: 0.04, include_handoff_digest: false,
        handoff_digest_max_chars: 0, anchor_conversations: 0,
        anchor_units_per_conversation: 0, anchor_budget_ratio: 0.0,
    })))?;
    let supervisor = Supervisor::new(RuntimeGeneration("continuity-ab".into()));
    supervisor.publish_services().await.map_err(|e| anyhow::anyhow!("{e}"))?;
    let ctx = supervisor.context().clone();
    let _id = ctx.provide(Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy))))
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let _policy = ctx.provide(registry.clone()).map_err(|e| anyhow::anyhow!("{e}"))?;
    let anchor = if enabled {
        Some(supervisor.spawn(ConversationAnchorPlugin, ConversationAnchorPluginConfig {
            store: store.clone(), config: ConversationAnchorConfig::default(),
        }).await.map_err(|e| anyhow::anyhow!("{e}"))?)
    } else { None };
    store.start_subject_dispatcher()?;
    let (broker, handle) = Broker::configured_runtime(Some(trial.clone()))?;
    let inbox = Arc::new(Inbox::new(16));
    for msg in [
        make(active.id, 20003, "青雀", trial.case.burst[0], 501)?,
        make(active.id, 20004, "米粒", trial.case.burst[1], 502)?,
    ] {
        store.retain_inbox_event(head.agent_id, &msg)?;
        inbox.sender().send(msg).await?;
    }
    let caps = ProviderCapabilities {
        binding: handle.binding().clone(), max_context_tokens: Some(18_000), vision: None,
    };
    let state = SubjectLoopState::new(head.agent_id, inbox, store.clone(), ctx, channels)?
        .with_broker(handle.clone()).with_model_capabilities(Some(caps))
        .with_max_tokens(Some(2048)).with_hooks(supervisor.hooks.clone());
    state.bind_context_profile()?;
    // Compact before selection. context.collect reads the previously committed
    // window, so triggering rollover in the test step itself is insufficient.
    let history = StoreHistory::new(store.clone(), scope, Arc::new(estimate_tokens));
    let leaf = history.leaf_seq()?.context("empty fixture")?;
    let used = history.read_range(0, leaf)?.iter().map(|i| i.tokens).sum();
    let model_caps = ModelCaps {
        model_id: trial.provider.model.clone(), max_context: 18_000, vision: None,
    };
    let candidate = registry.prepare(&history, &model_caps, used)?.0;
    registry.commit(candidate, &history)?;

    let worker = tokio::spawn(broker.run());
    let run = run_subject_loop_retaining_inbox(state, CancellationToken::new(), || trial.request.get().is_none());
    let status = tokio::time::timeout(Duration::from_secs(120), run).await;
    handle.request_stop();
    let _ = tokio::time::timeout(Duration::from_secs(5), worker).await;
    if let Some(fiber) = anchor { let _ = fiber.dispose().await; }
    let _ = supervisor.stop().await;
    status.context("subject timed out")??;
    let step = store.get_step(&head.branch_id, head.next_step_id)?.context("missing first step")?;
    let decision = step.decision_ref.context("no parsed decision")?;
    let parsed: StepDecision = serde_json::from_slice(&store.cas.read_object(&decision.digest)?)?;
    ensure!(store.load_subject(head.agent_id)?.0.committed_step_no == 1, "step not committed");
    let request = trial.request.get().context("no inference")?;
    ensure!(request["burst_visible"] == true, "missing live messages");
    ensure!(request["other_group_leak"] == false, "unrelated speaker or quotation leaked");
    ensure!(request["speaker_and_body_visible"] == json!([enabled, enabled]),
        "missing or unexpected speaker / group / message pairing");
    ensure!(request["seed_visible"] == enabled && request["anchor_visible"] == enabled,
        "invalid arm: inspect wire evidence");
    Ok(json!({"step":step.step_id,"publications":parsed.publication_intents}))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attribution_across_group_bursts() -> Result<()> {
    if std::env::var_os("SHENKO_LOCAL_MODEL_URL").is_none() || std::env::var_os("SHENKO_LOCAL_MODEL").is_none() {
        eprintln!("SKIP attribution_ab: no configured model");
        return Ok(());
    }
    let provider = LocalModelProvider::from_env()?.with_request_timeout_ms(90_000)?;
    let mut file = std::env::var_os("SHENKO_ATTRIBUTION_AB_EVIDENCE")
        .map(std::fs::File::create).transpose()?;
    let mut failures = 0;
    let paired_only = std::env::var("SHENKO_ATTRIBUTION_AB_PAIRED_ONLY").as_deref() == Ok("1");
    for case in CASES.iter().filter(|case| !paired_only || case.other.is_some()) {
        for (index, enabled) in [false, true, true].into_iter().enumerate() {
            let trial = Arc::new(Trial {
                provider:provider.clone(), request:OnceLock::new(), response:OnceLock::new(), case,
            });
            let result = sample(trial.clone(), enabled).await;
            failures += usize::from(result.is_err());
            let row = json!({
                "case":case.id,"arm":index,"enabled":enabled,"rubric":case.rubric,
                "model":provider.model,"request":trial.request.get(),"response":trial.response.get(),
                "parsed":result.as_ref().ok(),"error":result.as_ref().err().map(|e|format!("{e:#}")),
            });
            eprintln!("{row}");
            if let Some(out) = &mut file { writeln!(out, "{row}")?; out.flush()?; }
        }
    }
    ensure!(failures==0, "{failures} technical failures; manual behavioral scoring still required");
    Ok(())
}
