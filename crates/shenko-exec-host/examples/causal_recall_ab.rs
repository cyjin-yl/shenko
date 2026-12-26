//! 同一场景分别链接修复前和修复后的历史插件。所有渠道与历史均为合成数据，未安装发送器。
#[path = "../tests/support/causal.rs"]
mod causal;
#[path = "../tests/support/subject_ab.rs"]
mod fixture;
use anyhow::{Context, Result};
use fixture::*;
use serde_json::{Value, json};
use shenko_broker::{
    broker::Broker, local_provider::LocalModelProvider, request::ProviderCapabilities,
};
use shenko_channel_napcat::{channel::NapCatChannel, client::NapCatClient, config::NapCatConfig};
use shenko_compact_budget::{BudgetCompact, BudgetConfig};
use shenko_context_policy::{PolicyRegistry, StoreWindowLog, WindowLedger};
use shenko_exec_host::{HistoryHandler, MemoryHandler};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::{Supervisor, task::NativeTaskHandler};
use shenko_store::Store;
use shenko_subject::{
    Inbox, NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin, SubjectLoopState,
    run_subject_loop_retaining_inbox,
};
use shenko_types::{
    channel::{ChannelPlugin, ChannelRegistry},
    ids::EntityId,
    inbox::{InboxEvent, InboxEventKind},
    object::Digest,
    output::OutputAction,
    subject::StepDecision,
};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

const PURPOSE: &str = "上午十一点的扣1钩子实验，起因是主人让我去另一个群发一次诱饵，真正目的是钓出群里的复读 bot，弄清哪些账号会自动跟着回复。";

async fn sample(url: &str, model: &str, case: &str) -> Result<Value> {
    let dir = TempDir(std::env::temp_dir().join(format!("causal-{}", EntityId::new())));
    std::fs::create_dir_all(&dir.0)?;
    let db = dir.0.join("store.db");
    let store = Arc::new(Store::open(db.clone(), dir.0.join("cas"))?);
    let mut head = init_subject(&store).map_err(anyhow::Error::msg)?;
    causal::past(
        &store,
        &db,
        &mut head,
        3,
        "行，那就按刚才说的做一次吧。",
        PURPOSE,
    )?;
    for n in 0..8 {
        store.append_subject_raw_fact(&head, EntityId::new(), "assistant", &json!({"v":1,"text":format!("其他群闲聊第{n}条，{}", "大家聊到晚饭后去散步，天气很好。".repeat(260))}))?;
    }
    store.append_subject_raw_fact(&head,EntityId::new(),"assistant",&json!({"v":1,"text":"压缩笔记：上午十一点在群里做过扣1实验，有几个账号跟着回了1。名单已经整理。"}))?;
    let scope = EntityId(head.branch_id.0);
    let supervisor = Supervisor::new(head.software_generation.clone());
    supervisor.publish_services().await?;
    let ctx = supervisor.context().clone();
    let _identity = ctx.provide(Arc::new(IdentityService::new(Arc::new(
        DefaultIdentityPolicy,
    ))))?;
    let registry = Arc::new(PolicyRegistry::with_ledger(WindowLedger::new(Arc::new(
        StoreWindowLog::new(store.clone(), scope),
    ))));
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig {
        trigger_ratio: 0.7,
        recent_ratio: 0.12,
        anchor_conversations: 0,
        include_handoff_digest: false,
        ..Default::default()
    })))?;
    let _policy = ctx.provide(registry)?;
    supervisor
        .spawn(
            NativeChildPlugin,
            (store.clone(), head.software_generation.clone()),
        )
        .await?;
    let handlers: Vec<Arc<dyn NativeTaskHandler>> = vec![
        Arc::new(HistoryHandler::new(store.clone())),
        Arc::new(MemoryHandler::new(store.clone())),
        Arc::new(HistoryHandler::inspect(store.clone())),
    ];
    for handler in handlers {
        supervisor.spawn(NativeTaskHandlerPlugin, handler).await?;
    }
    let native = ctx.try_service::<NativeChildService>()?;
    let cfg = NapCatConfig {
        bot_qq: BOT_QQ,
        ..Default::default()
    };
    let (client, _, _) = NapCatClient::new(cfg.clone());
    let channel = Arc::new(NapCatChannel::new(cfg, Arc::new(client)));
    let mut channels = ChannelRegistry::new();
    channels.register(channel.clone())?;
    let text = match case {
        "cause" => "上午那个扣1钩子到底是干嘛的？目的起因是什么？",
        "chat" => "在吗？下午好呀，给我回个招呼吧！",
        _ => anyhow::bail!("未知场景"),
    };
    let env = channel
        .classify("napcat", &group_payload(7001, 20001, "小松", text, 999))
        .context("入站消息")?;
    let event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        created_at: chrono::Utc::now(),
        source: "napcat".into(),
        payload: serde_json::to_value(env)?,
    };
    store.start_subject_dispatcher()?;
    store.retain_inbox_event(head.agent_id, &event)?;
    let inbox = Arc::new(Inbox::new(8));
    inbox.sender().send(event).await?;
    let (broker, handle) =
        Broker::with_local_provider(LocalModelProvider::new(url.into(), model.into()), 1)?;
    let caps = ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(32000),
        vision: None,
    };
    let broker_task = tokio::spawn(broker.run());
    let mut turns = Vec::new();
    let mut retrieved = false;
    for _ in 0..5 {
        let (_, pending) = store.load_subject(head.agent_id)?;
        // R0 替换步继承被撤回步骤的纠错证据。仅当出现新的失败或步骤更替时交回控制权。
        let retry_at_entry = pending.retry_reason_ref.clone();
        let state = SubjectLoopState::new(
            head.agent_id,
            inbox.clone(),
            store.clone(),
            ctx.clone(),
            channels.clone(),
        )?
        .with_broker(handle.clone())
        .with_model_capabilities(Some(caps.clone()))
        .with_hooks(supervisor.hooks.clone())
        .with_max_tokens(Some(2048));
        let reader = store.clone();
        let end = tokio::time::timeout(
            Duration::from_secs(150),
            run_subject_loop_retaining_inbox(state, CancellationToken::new(), move || {
                reader.load_subject(head.agent_id).is_ok_and(|(h, s)| {
                    h.next_step_id == pending.step_id && s.retry_reason_ref == retry_at_entry
                })
            }),
        )
        .await?;
        let step = store
            .get_step(&head.branch_id, pending.step_id)?
            .context("步骤")?;
        let Some(decision) = step.decision_ref else {
            let rejected = step
                .model_outcome_ref
                .as_ref()
                .map(|r| store.cas.read_object(&r.digest))
                .transpose()?
                .and_then(|b| {
                    serde_json::from_slice::<shenko_types::subject::SubjectModelOutcome>(&b).ok()
                });
            turns.push(json!({"loop_result":format!("{end:?}"),"state":step.state,"calls":rejected.map(|o|o.tool_calls),"errors":store.recent_runtime_errors(head.agent_id,2)?}));
            if step.state == shenko_types::subject::SubjectStepState::Retired {
                continue;
            }
            break;
        };
        let decision: StepDecision =
            serde_json::from_slice(&store.cas.read_object(&decision.digest)?)?;
        let plan = step.input_plan_ref.context("S0")?;
        let bytes = store.cas.read_object(&plan.digest)?;
        let visible = String::from_utf8_lossy(&bytes);
        if turns.is_empty() {
            anyhow::ensure!(!visible.contains("复读 bot"), "历史目的进入了初始上下文");
        }
        let mut actions = Vec::new();
        let mut replied = false;
        for control in &decision.output.controls {
            match &control.action {
                OutputAction::Reply { target, text } => {
                    replied = true;
                    actions.push(json!({"reply":text,"group":target.id,"kind":target.kind,"after_evidence":retrieved && visible.contains("复读 bot")}));
                }
                OutputAction::Delegate {
                    definition: Some(d),
                    ..
                } => actions.push(json!({"tool":d.kind,"input":d.input})),
                action => actions.push(serde_json::to_value(action)?),
            }
        }
        let mut receipts = Vec::new();
        for intent in &decision.delegated_task_intents {
            let result = tokio::time::timeout(Duration::from_secs(15), async {
                loop {
                    native.run_once().await?;
                    if let Some(t) = store.native_task_result(intent.intent_id)? {
                        break anyhow::Ok(t.result);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await??;
            let found = result.as_ref().is_some_and(|v| {
                v["reasoning"].as_str() == Some(PURPOSE)
                    || v["matches"].as_array().is_some_and(|m| {
                        m.iter().any(|hit| {
                            hit["matched_in"] == "reasoning"
                                && hit["match_excerpt"]
                                    .as_str()
                                    .is_some_and(|s| s.contains(PURPOSE))
                        })
                    })
            });
            retrieved |= found;
            receipts.push(json!({"found":found,"status":result.as_ref().map(|v|&v["status"]),"receipt":Digest::blake3(&serde_json::to_vec(&result)?)}));
        }
        turns.push(json!({"plan":plan.digest,"actions":actions,"text":decision.output.text,"receipts":receipts}));
        let tool_error = decision
            .output
            .controls
            .iter()
            .any(|c| matches!(c.action, OutputAction::ToolError { .. }));
        if replied || (decision.delegated_task_intents.is_empty() && !tool_error) {
            break;
        }
    }
    broker_task.abort();
    let _ = supervisor.stop().await;
    Ok(json!({"turns":turns}))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let url = std::env::var("SHENKO_LOCAL_MODEL_URL")?;
    let model = std::env::var("SHENKO_LOCAL_MODEL")?;
    let source = std::env::var("SHENKO_SOURCE_REVISION")?;
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .unwrap_or_else(|_| "16".into())
        .parse()?;
    for i in 0..samples {
        for case in ["cause", "chat"] {
            let result = sample(&url, &model, case).await?;
            println!(
                "{}",
                json!({"source":source,"model":model,"case":case,"sample":i,"result":result})
            );
        }
    }
    Ok(())
}
