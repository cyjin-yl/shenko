#[path = "support/subject_ab.rs"]
mod fixture;
#[path = "support/live.rs"]
mod live;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use shenko_compact_live::{LiveCompactConfig, LiveCompactPolicy, POLICY_ID};
use shenko_context_policy::{
    HistorySource, ModelCaps, PolicyRegistry, StoreHistory, StoreWindowLog, WindowEntry,
    WindowLedger, estimate_tokens,
};
use shenko_exec_host::HistoryHandler;
use shenko_kernel::task::{NativeTaskHandler, NativeTaskInvocation};
use shenko_store::{HISTORY_NORMALIZED_BYTES, Store};
use shenko_types::{
    agent::CallContext,
    ids::*,
    operation::AuthorityRef,
    store::WriteBatch,
    subject::SubjectBranchHead,
    task::{RunMode, TaskInvocation, TaskRecord, TaskState},
};
use std::sync::Arc;

// 经真实执行器和 E1 归一化交付，不能用 Store 的无界原始读取代替模型拿到的结果。
async fn read(store: &Arc<Store>, head: &SubjectBranchHead, seq: i64) -> Result<Value> {
    let handler = HistoryHandler::new(store.clone());
    let descriptor = handler.descriptor()?;
    let input = json!({"op":"read","seq":seq});
    let input_ref = store
        .cas
        .seal_object(
            input.to_string().as_bytes(),
            "application/json",
            "fixture",
            "json",
            1,
        )?
        .object;
    let task_id = EntityId::new();
    let mut task = TaskRecord::subject_root(task_id, head.agent_id, input_ref, head.committed_at);
    task.kind = descriptor.kind;
    task.implementation_ref = descriptor.implementation_ref;
    task.created_by_step_id = Some(head.next_step_id);
    let invocation_id = EntityId::new();
    let epoch = head.controller_epoch;
    task.state = TaskState::Running {
        checkpoint_ref: None,
        invocation_id,
        mode: RunMode::Run,
        epoch,
    };
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task.clone());
    store.commit(batch)?;
    let task_invocation = TaskInvocation {
        task_id,
        task_revision: task.task_revision,
        record_revision: task.record_revision,
        invocation_id,
        epoch,
        software_generation: head.software_generation.clone(),
        worker_id: EntityId::new(),
        node_id: EntityId::new(),
    };
    let mut context = CallContext::new_system(head.software_generation.clone());
    context.task_id = Some(task_id);
    context.invocation_id = Some(invocation_id);
    context.controller_epoch = epoch;
    let operation = handler
        .execute(NativeTaskInvocation {
            context,
            task_invocation,
            task,
            operation_id: EntityId::new(),
            authority: AuthorityRef {
                delegation_id: task_id,
                delegation_revision: RecordRevision(0),
                decision_ref: EntityId::new(),
            },
            input,
            child_tools: None,
            cancellation: Default::default(),
        })
        .await?;
    let receipt = store.external_operation_evidence(operation.operation_id)?;
    let normalized = receipt[0]
        .normalized_ref
        .as_ref()
        .context("缺少归一化回执")?;
    Ok(serde_json::from_slice(
        &store.cas.read_object(&normalized.digest)?,
    )?)
}

#[tokio::test]
async fn committed_native_preview_is_readable_after_uninstall() -> Result<()> {
    for (kind, body, fits, preview) in [
        ("workspace.read", "a".repeat(21 * 1024), true, true),
        ("workspace.read", "a".repeat(155 * 1024), true, true),
        ("workspace.read", "a".repeat(180 * 1024), false, false),
        ("workspace.read", "\\".repeat(60 * 1024), false, false),
        (
            "workspace.edit.replace",
            "a".repeat(140 * 1024),
            true,
            false,
        ),
        ("history.query", "a".repeat(140 * 1024), true, false),
    ] {
        let dir = fixture::TempDir(std::env::temp_dir().join(format!("live-{}", EntityId::new())));
        std::fs::create_dir_all(&dir.0)?;
        let db = dir.0.join("store.db");
        let store = Arc::new(Store::open(db.clone(), dir.0.join("cas"))?);
        let head = fixture::init_subject(&store).map_err(anyhow::Error::msg)?;
        let scope = EntityId(head.branch_id.0);
        let text = format!("标题\n{body}\nHTTP 404: missing part\n正文末尾");
        let raw = live::past_read(&store, &db, &head, kind, &text)?;
        // 最近一次完成的写入计入保留轮，旧读取才有资格被替换。
        if preview {
            live::past_read(&store, &db, &head, "workspace.edit.replace", "已修改")?;
        }
        let payload = fixture::group_payload(7001, 20001, "小松", "继续", 999);
        store.append_subject_raw_fact(
            &head,
            EntityId::new(),
            "user",
            &json!({"v":1,"text":"继续","inbox_event":{"source":"napcat","payload":payload}}),
        )?;
        let bytes = serde_json::to_vec(&raw.read_response())?.len();
        assert_eq!(bytes <= HISTORY_NORMALIZED_BYTES, fits, "{kind} {bytes}");
        let history = StoreHistory::new(store.clone(), scope, Arc::new(estimate_tokens));
        let items = history.read_range(0, raw.seq as u64)?;
        let result = items.last().unwrap();
        assert_eq!(result.text.lines().count(), 1);
        assert_eq!(result.readable_in_full, fits);
        let fact = result.native_tool.as_ref().unwrap();
        assert_eq!(fact.task_kind.as_deref(), Some(kind));
        assert_ne!(fact.name, kind);
        let registry = PolicyRegistry::with_ledger(WindowLedger::new(Arc::new(
            StoreWindowLog::new(store.clone(), scope),
        )));
        let mut config = LiveCompactConfig {
            min_tokens: 0,
            keep_rounds: usize::from(preview),
            ..Default::default()
        };
        config.ingress.read_hard_cap_tokens = 4000;
        let epoch = registry.install(Arc::new(
            LiveCompactPolicy::new(config).map_err(anyhow::Error::msg)?,
        ))?;
        let caps = ModelCaps {
            model_id: "fixture".into(),
            max_context: 6000,
            vision: None,
        };
        let candidate = registry.prepare(&history, &caps, items.iter().map(|i| i.tokens).sum());
        if !preview {
            assert!(candidate.is_err(), "{kind} {bytes}");
            if !fits {
                assert_eq!(
                    read(&store, &head, raw.seq).await?["error"]["code"],
                    "normalized_result_too_large"
                );
            }
            continue;
        }
        let committed = registry.commit(candidate?.0, &history)?;
        for disabled in [false, true] {
            if disabled {
                assert!(registry.uninstall(POLICY_ID, epoch));
            }
            let window = registry.ledger().current()?;
            assert_eq!(window.id, committed.id);
            let WindowEntry::Pointer { note, .. } = &window.entries[1] else {
                anyhow::bail!("没有预览")
            };
            assert!(
                note.contains("[live-compact:preview") && note.contains("HTTP 404: missing part")
            );
            let prefix = format!("[tool_metadata] #{} 正文另列 ", raw.seq);
            let metadata = note
                .lines()
                .find_map(|line| line.strip_prefix(&prefix))
                .context("缺少原生回执元数据")?;
            let mut expected: Value = serde_json::from_str(&result.text)?;
            expected["result"]["observation"]
                .as_object_mut()
                .context("缺少原生 observation")?
                .remove("text");
            assert_eq!(serde_json::from_str::<Value>(metadata)?, expected);
            let seq = note
                .split_once("history.query op=read seq=")
                .context("没有回读地址")?
                .1
                .split_once(".]")
                .context("回读序号缺少结束符")?
                .0
                .parse()?;
            let response = read(&store, &head, seq).await?;
            assert_eq!(response["event"]["data"].as_str(), Some(raw.data.as_str()));
            let data: Value = serde_json::from_str(response["event"]["data"].as_str().unwrap())?;
            assert_eq!(data["evidence"]["result"]["observation"]["text"], text);
        }
    }
    Ok(())
}
