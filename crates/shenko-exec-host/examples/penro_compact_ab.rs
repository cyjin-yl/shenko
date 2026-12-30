//! 在合成历史上比较默认 Budget 窗口与显式首选 Penro (`penro-compact`) 的第一步。
//! 使用真实 Store、SubjectLoopState、Broker、LocalModelProvider、HistoryHandler 与解析器；
//! 只登记模拟渠道，不安装发送器。
#[path = "../tests/support/subject_ab.rs"]
mod fixture;
#[path = "../tests/support/live.rs"]
mod live;
use anyhow::{Context, Result};
use fixture::*;
use serde_json::{Value, json};
use shenko_broker::{
    broker::Broker, local_provider::LocalModelProvider, request::ProviderCapabilities,
};
use shenko_channel_napcat::{channel::NapCatChannel, client::NapCatClient, config::NapCatConfig};
use shenko_compact_budget::{BudgetCompact, BudgetConfig};
use shenko_compact_live::{PENRO_POLICY_ID, PenroCompactConfig, PenroCompactPolicy};
use shenko_context_policy::{PolicyRegistry, StoreWindowLog, WindowLedger};
use shenko_exec_host::HistoryHandler;
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::{Supervisor, task::NativeTaskHandler};
use shenko_store::Store;
use shenko_subject::{
    Inbox, NativeChildPlugin, NativeTaskHandlerPlugin, SubjectLoopState,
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

async fn sample(url: &str, model: &str, case: &str, enabled: bool, sample: usize) -> Result<Value> {
    let dir = TempDir(std::env::temp_dir().join(format!("penro-ab-{}", EntityId::new())));
    std::fs::create_dir_all(&dir.0)?;
    let db = dir.0.join("store.db");
    let store = Arc::new(Store::open(db.clone(), dir.0.join("cas"))?);
    let head = init_subject(&store).map_err(anyhow::Error::msg)?;
    let (label, answer) = match case {
        "edge" => ("封面编号", format!("YC-{}", 8103 + sample * 29)),
        "middle" => ("第六箱编号", format!("XR-{}", 3659 + sample * 31)),
        _ => anyhow::bail!("未知场景: {case}"),
    };
    let line = format!("{label}为 {answer}");
    let filler = "archive entry 0000\n".repeat(3250);
    let body = match case {
        "edge" => format!("{line}\n{filler}{filler}"),
        _ => format!("{filler}{line}\n{filler}"),
    };
    let row = live::past_read(&store, &db, &head, "workspace.read", &body)?;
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
    registry.install(Arc::new(BudgetCompact::new(BudgetConfig::default())))?;
    if enabled {
        registry.install(Arc::new(
            PenroCompactPolicy::new(PenroCompactConfig::default()).map_err(anyhow::Error::msg)?,
        ))?;
        registry.apply_preference(vec![PENRO_POLICY_ID.into()]);
    }
    let _policy = ctx.provide(registry.clone())?;
    supervisor
        .spawn(
            NativeChildPlugin,
            (store.clone(), head.software_generation.clone()),
        )
        .await?;
    let handler: Arc<dyn NativeTaskHandler> = Arc::new(HistoryHandler::new(store.clone()));
    supervisor.spawn(NativeTaskHandlerPlugin, handler).await?;
    let cfg = NapCatConfig {
        bot_qq: BOT_QQ,
        ..Default::default()
    };
    let (client, _, _) = NapCatClient::new(cfg.clone());
    let channel = Arc::new(NapCatChannel::new(cfg, Arc::new(client)));
    let mut channels = ChannelRegistry::new();
    channels.register(channel.clone())?;
    let text = format!(
        "刚才查的档案里，{label}是什么？请在本群只回复编号本身。没看到就先查原始历史，别猜。"
    );
    let env = channel
        .classify("napcat", &group_payload(7001, 20001, "小松", &text, 999))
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
    let (_, pending) = store.load_subject(head.agent_id)?;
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
        anyhow::bail!(
            "主体未提交决策 {end:?} {:?} {:?}",
            step.state,
            store.recent_runtime_errors(head.agent_id, 2)?
        );
    };
    let decision: StepDecision = serde_json::from_slice(&store.cas.read_object(&decision.digest)?)?;
    let plan = step.input_plan_ref.context("S0")?;
    let bytes = store.cas.read_object(&plan.digest)?;
    let visible = String::from_utf8_lossy(&bytes);
    let window = registry.ledger().current()?;
    let selected = window.policy_id.as_deref().context("未采用压缩窗口")?;
    anyhow::ensure!(
        selected
            == if enabled {
                PENRO_POLICY_ID
            } else {
                shenko_compact_budget::POLICY_ID
            },
        "实际采用 {selected}"
    );
    let has_pointer = visible.contains("[penro-compact:pointer history.query seq");
    anyhow::ensure!(has_pointer == enabled, "折叠指针与所选策略不符");
    let mut actions = Vec::new();
    for control in &decision.output.controls {
        actions.push(match &control.action {
            OutputAction::Reply { target, text } => {
                json!({"reply":text,"group":target.id,"kind":target.kind})
            }
            OutputAction::Delegate {
                definition: Some(d),
                ..
            } => json!({"tool":d.kind,"input":d.input}),
            action => serde_json::to_value(action)?,
        });
    }
    broker_task.abort();
    supervisor.stop().await?;
    Ok(json!({
        "policy": selected,
        "plan": plan.digest,
        "source_seq": row.seq,
        "body_digest": Digest::blake3(body.as_bytes()),
        "expected": answer,
        "visible": visible.contains(&answer),
        "has_pointer": has_pointer,
        "actions": actions,
        "text": decision.output.text,
    }))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let url = std::env::var("SHENKO_LOCAL_MODEL_URL")?;
    let model = std::env::var("SHENKO_LOCAL_MODEL")?;
    let source = std::env::var("SHENKO_SOURCE_REVISION")?;
    let start: usize = std::env::var("SHENKO_START_SAMPLE")
        .unwrap_or_else(|_| "1".into())
        .parse()?;
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .unwrap_or_else(|_| "16".into())
        .parse()?;
    for i in start..=(start + samples - 1) {
        for case in ["edge", "middle"] {
            for enabled in [i % 2 == 0, i % 2 != 0] {
                let result = sample(&url, &model, case, enabled, i).await?;
                println!(
                    "{}",
                    json!({"source":source,"model":model,"case":case,"sample":i,"enabled":enabled,"result":result})
                );
            }
        }
    }
    Ok(())
}
