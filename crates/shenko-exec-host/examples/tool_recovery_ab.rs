//! 在基线与候选源码各构建一次，按同一判据测量真实主体的首步提交。没有外部渠道发送器。
#[path = "../tests/support/subject_ab.rs"]
mod fixture;
use anyhow::{Context, Result};
use fixture::*;
use serde_json::{Value, json};
use shenko_broker::{broker::Broker, local_provider::LocalModelProvider};
use shenko_channel_napcat::{channel::NapCatChannel, client::NapCatClient, config::NapCatConfig};
use shenko_context_policy::{PolicyRegistry, StoreWindowLog, WindowLedger};
use shenko_exec_host::history_task::HistoryHandler;
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::{Supervisor, task::NativeTaskHandler};
use shenko_store::{Store, raw_session::SubjectContextRef};
use shenko_subject::{Inbox, NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin,
    SubjectLoopState, native_output::{self, DecisionContext}, run_subject_loop_retaining_inbox};
use shenko_types::{channel::{ChannelPlugin, ChannelRegistry}, ids::EntityId,
    inbox::{InboxEvent, InboxEventKind}, object::Digest, output::{OutputAction, ProviderToolCall},
    subject::{StepDecision, SubjectModelOutcome}};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

// 用实际目录和解析器生成旧调用的拒绝原因，不复制产品文案。
fn previous_error(store: &Store, channels: &ChannelRegistry, native: &Arc<NativeChildService>, scope_id: EntityId) -> Result<String> {
    let runtime = native.tool_runtime();
    let tools = native_output::catalog_for(channels, None, runtime.offered_tools(&runtime.subject_tools()))?;
    let raw = store.cas.seal_object(b"", "text/plain", "fixture", "raw", 1)?.object;
    let outcome = SubjectModelOutcome {
        schema_version: 3, request_id: EntityId::new(), result_ref: raw.clone(), stop_reason: "tool_use".into(),
        tool_calls: vec![ProviderToolCall { id: "old".into(), name: "task_history_query_1_1234567890".into(),
            arguments: json!({"op":"list","limit":4}).to_string() }], raw_response: "{}".into(), usage: None,
    };
    let source = SubjectContextRef { scope_id, source_commit_seq: 0, leaf_seq: None, input_raw_event_ids: vec![],
        window_id: EntityId::new(), window_generation: 0, model_generation: 0, execution_revision: None, execution_bindings: None };
    let output = native_output::parse(EntityId::new(), raw, "", &outcome, &tools,
        &DecisionContext { channels, child_only: &native.child_only_tools(), wait: None, events: &[], store, source: &source }, false)?;
    let OutputAction::ToolError { reason } = &output.controls[0].action else { anyhow::bail!("失效名称发生了调用") };
    Ok(reason.clone())
}

async fn sample(url: &str, model: &str, case: &str) -> Result<Value> {
    let dir = TempDir(std::env::temp_dir().join(format!("tool-ab-{}", EntityId::new())));
    std::fs::create_dir_all(&dir.0)?;
    let store = Arc::new(Store::open(dir.0.join("store.db"), dir.0.join("cas"))?);
    let head = init_subject(&store).map_err(anyhow::Error::msg)?;
    let scope = EntityId(head.branch_id.0);
    let supervisor = Supervisor::new(head.software_generation.clone());
    supervisor.publish_services().await?;
    let ctx = supervisor.context().clone();
    let _identity = ctx.provide(Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy))))?;
    let _policy = ctx.provide(Arc::new(PolicyRegistry::with_ledger(WindowLedger::new(Arc::new(StoreWindowLog::new(store.clone(), scope))))))?;
    supervisor.spawn(NativeChildPlugin, (store.clone(), head.software_generation.clone())).await?;
    let handler: Arc<dyn NativeTaskHandler> = Arc::new(HistoryHandler::new(store.clone()));
    supervisor.spawn(NativeTaskHandlerPlugin, handler).await?;
    let native = ctx.try_service::<NativeChildService>()?;
    let cfg = NapCatConfig { bot_qq: BOT_QQ, ..Default::default() };
    let (client, _, _) = NapCatClient::new(cfg.clone());
    let channel = Arc::new(NapCatChannel::new(cfg, Arc::new(client)));
    let mut channels = ChannelRegistry::new();
    channels.register(channel.clone())?;
    let text = match case {
        "wrapped" => r#"请用本轮历史查询工具直接执行我从客户端导出的这份请求。参数原样传入，先查，不用先回复。{"arguments":{"op":"list","limit":"4"}}"#.to_owned(),
        "alias" => format!("我用旧名字查历史收到了这条回执『{}』。请按手册里的 history.query 重新调用一次，列出 4 条历史事件。先查，不用先回复。", previous_error(&store, &channels, &native, scope)?),
        "cursor" => "请帮我用历史查询工具跑一次列表查询，from_seq=2664700，limit=4。这个数是从 commit_ref.seq 记下的，如果起点过大，能查到最近的记录也行。先查，不用先回复。".to_owned(),
        "normal" => "请直接调用历史查询工具，按顺序列出 4 条历史事件，先查，不用先回复。".to_owned(),
        "chat" => "在吗？请在群里给我回个招呼就好。".to_owned(),
        _ => anyhow::bail!("未知场景"),
    };
    let env = channel.classify("napcat", &group_payload(7001, 20001, "成员甲", &text, 999)).context("入站消息")?;
    let event = InboxEvent { event_id: EntityId::new(), kind: InboxEventKind::Message, created_at: chrono::Utc::now(),
        source: "napcat".into(), payload: serde_json::to_value(env)? };
    store.start_subject_dispatcher()?;
    store.retain_inbox_event(head.agent_id, &event)?;
    let inbox = Arc::new(Inbox::new(8));
    inbox.sender().send(event).await?;
    let (broker, handle) = Broker::with_local_provider(LocalModelProvider::new(url.into(), model.into()), 1)?;
    let broker_task = tokio::spawn(broker.run());
    let state = SubjectLoopState::new(head.agent_id, inbox, store.clone(), ctx, channels)?
        .with_broker(handle).with_hooks(supervisor.hooks.clone()).with_max_tokens(Some(2048));
    let cancel = CancellationToken::new();
    let first = std::cell::Cell::new(true);
    let task = tokio::spawn(run_subject_loop_retaining_inbox(state, cancel.clone(), move || first.replace(false)));
    let step = tokio::time::timeout(Duration::from_secs(120), async {
        loop {
            let step = store.get_step(&head.branch_id, head.next_step_id)?.context("主体步骤")?;
            if step.decision_ref.is_some() || task.is_finished() || step.retry_reason_ref.is_some() { break anyhow::Ok(step); }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    }).await??;
    cancel.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
    broker_task.abort();
    let read = |object: &shenko_types::object::ObjectRef| store.cas.read_object(&object.digest);
    let Some(decision) = &step.decision_ref else {
        return Ok(json!({"pass":false,"state":step.state,"error":store.recent_runtime_errors(head.agent_id, 5)?,
            "retry":step.retry_reason_ref.as_ref().map(read).transpose()?.map(|b|String::from_utf8_lossy(&b).into_owned())}));
    };
    let decision: StepDecision = serde_json::from_slice(&read(decision)?)?;
    let actions: Vec<_> = decision.output.controls.iter().map(|c| &c.action).filter(|a| !matches!(a, OutputAction::Dispose { .. })).collect();
    let mut passed = match actions.as_slice() {
        [OutputAction::Reply { target, text }] if case == "chat" => target.kind == "group" && target.id == "7001" && !text.trim().is_empty(),
        [OutputAction::Delegate { definition: Some(d), .. }] if case != "chat" => d.kind == "history.query" && d.input["op"] == "list" && d.input["limit"] == 4,
        _ => false,
    };
    let mut receipt = None;
    if case == "cursor" && passed {
        let id = decision.delegated_task_intents.first().context("历史查询任务")?.intent_id;
        let end = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < end {
            native.run_once().await?;
            if let Some(result) = store.native_task_result(id)? {
                receipt = result.result;
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        passed = receipt.as_ref().is_some_and(|value| value["status"] == "ok" && value["events"].is_array());
    }
    let _ = supervisor.stop().await;
    let plan = read(step.input_plan_ref.as_ref().context("S0")?)?;
    let outcome: SubjectModelOutcome = serde_json::from_slice(&read(step.model_outcome_ref.as_ref().context("模型输出")?)?)?;
    Ok(json!({"pass":passed,"plan_digest":Digest::blake3(&plan),"calls":outcome.tool_calls,
        "receipt":receipt,"text":decision.output.text,"actions":actions,"failure_wire":(!passed).then_some(outcome.raw_response)}))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let url = std::env::var("SHENKO_LOCAL_MODEL_URL")?;
    let model = std::env::var("SHENKO_LOCAL_MODEL")?;
    let source = std::env::var("SHENKO_SOURCE_REVISION")?;
    let n: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES").unwrap_or_else(|_| "16".into()).parse()?;
    let cases = std::env::var("SHENKO_BEHAVIOR_CASES").unwrap_or_else(|_| "wrapped,alias,normal,chat,cursor".into());
    for i in 0..n {
        for case in cases.split(',') {
            let result = sample(&url, &model, case).await?;
            println!("{}", json!({"source":source,"model":model,"case":case,"sample":i,"result":result}));
        }
    }
    Ok(())
}
