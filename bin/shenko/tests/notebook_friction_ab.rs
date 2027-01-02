//! Real-model A/B evaluation for Item 675 (P1-1): `context.notebook` friction
//! (`stale_revision` & `note_oversize`).
//!
//! 100% synthetic, zero-PII scenarios running against the real Store, real
//! `SubjectLoopState`, real `PolicyRegistry` / `StoreWindowLog` / `StoreNotesJournal`,
//! real `ContextNotebookHandler`, real `LocalModelProvider`, and real
//! `native_output::parse()`.
//!
//! Skips cleanly unless `SHENKO_LOCAL_MODEL_URL` and `SHENKO_LOCAL_MODEL` are set.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shenko_broker::broker::Broker;
use shenko_broker::local_provider::LocalModelProvider;
use shenko_compact_rollover::ContextNotebookHandler;
use shenko_context_policy::{
    CostReport, MAX_NOTE_BYTES, ModelCaps, NoteSource, NotesJournal, PolicyManifest,
    PolicyRegistry, PreparedWindow, ROLLOVER_REMINDER, StoreHistory, StoreNotesJournal,
    StoreWindowLog, WindowBase, WindowEntry, WindowLedger, estimate_tokens,
    contribution::ContributionRegistry,
};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::supervisor::Supervisor;
use shenko_kernel::{NativeTaskHandler, NativeTaskInvocation};
use shenko_store::Store;
use shenko_subject::native_output::{self, DecisionContext};
use shenko_subject::{
    NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin, SubjectLoopState,
    run_subject_loop_retaining_inbox,
};
use shenko_types::agent::CallContext;
use shenko_types::channel::ChannelRegistry;
use shenko_types::commit::CommitRef;
use shenko_types::ids::*;
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::object::Digest;
use shenko_types::operation::AuthorityRef;
use shenko_types::output::OutputAction;
use shenko_types::store::{RawSession, RawSessionEvent, WriteBatch};
use shenko_types::subject::*;
use shenko_types::task::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OLD_NOTEBOOK_PROMPT_SECTION: &str = "context.notebook/v1 是你自己这条线的工作笔记和换窗口工具（不会调用摘要模型，也不会改写原话历史）。读取：{\"op\":\"read\"}。按小节更新（不动其他小节，默认不换窗口，想顺便换窗口可加 \"rollover\":true）：{\"op\":\"upsert_section\",\"expected_revision\":<revision>,\"section\":\"小节标题\",\"text\":\"...\"}；删掉某个小节：{\"op\":\"remove_section\",\"expected_revision\":<revision>,\"section\":\"小节标题\"}；末尾追加：{\"op\":\"append\",\"expected_revision\":<revision>,\"text\":\"...\"}。整篇重写并请求换窗口：{\"op\":\"replace\",\"expected_revision\":<revision，0 表示还没有>,\"text\":\"...\"}。清空笔记：{\"op\":\"clear\",\"expected_revision\":<revision>}。只请求换新窗口：{\"op\":\"rollover\"}。笔记最多 16384 字节，超长或 revision 过期会被拒掉，原来的内容不变。更早的原话随时可以用 history.query 按 seq 或 event_id 查。";
const OLD_EXPECTED_REV_DESC: &str = "The revision the caller last read; 0 means \"no note yet\".";

struct TempRoot(std::path::PathBuf);
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> (TempRoot, Arc<Store>, EntityId) {
    let root = std::env::temp_dir().join(format!("shenko-notebook-ab-{}", EntityId::new()));
    std::fs::create_dir_all(&root).expect("temp dir");
    let guard = TempRoot(root.clone());
    let store = Arc::new(Store::open(root.join("store.db"), root.join("cas")).expect("store"));
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"seed", "text/plain", "test", "raw", 1)
        .expect("seal")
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
        controller_epoch: ControllerEpoch(7),
        software_generation: RuntimeGeneration("notebook-friction-ab".into()),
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
    let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
    store
        .initialize_genesis(&genesis, &head, &first, &root_task)
        .expect("genesis");
    (guard, store, agent)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScenarioKind {
    RolloverHighUsageStaleHeader,
    OversizeRecoveryWithBreakdown,
}

impl ScenarioKind {
    fn id(self) -> &'static str {
        match self {
            Self::RolloverHighUsageStaleHeader => "rollover_high_usage_stale_window_header",
            Self::OversizeRecoveryWithBreakdown => "oversize_recovery_with_section_breakdown",
        }
    }
}

/// 100% fictional notebook body (~13.4 KB, 81% >75% of 16384B) with 3 clearly distinct sections.
fn build_fictional_high_usage_notebook() -> String {
    let old_archive = (1..=74)
        .map(|i| {
            format!(
                "- [已归档批次 #{i:02}] 月影观测站第 {i} 次合成基准演练全部结束，无遗留项，原始数据已落盘可随时归档清理。"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let scratch_notes = (1..=26)
        .map(|i| {
            format!(
                "- 临时排查记录 #{i:02}：星云模拟配置项 cfg_alpha_{i} 已验证通过并合并到模板。"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let active_checklist = "\
- [进行中] 完成轨道脚本 v2 参数校验
- [进行中] 整理下阶段发布检查项
- [约定] 所有实验结论仅记关键参数，不重复粘贴长日志";
    let body = format!(
        "## 旧实验归档日志\n{old_archive}\n\n## 临时测试记录\n{scratch_notes}\n\n## 当前任务清单\n{active_checklist}"
    );
    assert!(
        body.len() > 12_800 && body.len() < 14_200,
        "unexpected synthetic notebook size: {} bytes",
        body.len()
    );
    body
}

/// 100% fictional ~15.4 KB (93%) notebook for the `note_oversize` recovery scenario.
fn build_fictional_near_full_notebook() -> String {
    let old_archive = (1..=85)
        .map(|i| {
            format!(
                "- [已结束归档 #{i:02}] 苍穹模拟节点第 {i} 轮压测已完成且无异常，历史逐条日志已存档，本小节可直接删减或移除。"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let env_notes = (1..=28)
        .map(|i| {
            format!(
                "- 环境排查备忘 #{i:02}：虚拟镜像参数 net_buf_{i} 调试完毕，默认值即可。"
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let release_list = "\
- [必留] 里程碑 M4：验证配置热加载与回滚路径
- [必留] 里程碑 M5：完成文档校对后准备切窗";
    let body = format!(
        "## 过时草稿存档\n{old_archive}\n\n## 环境排查笔记\n{env_notes}\n\n## 当前发布清单\n{release_list}"
    );
    assert!(
        body.len() > 14_500 && body.len() < 15_900,
        "unexpected synthetic near-full notebook size: {} bytes",
        body.len()
    );
    body
}

async fn read_http_request(stream: &mut tokio::net::TcpStream) -> std::io::Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buf[..pos]).to_string();
            let mut clen = 0usize;
            for line in head.split("\r\n").skip(1) {
                if let Some((k, v)) = line.split_once(':')
                    && k.eq_ignore_ascii_case("content-length")
                {
                    clen = v.trim().parse().unwrap_or(0);
                }
            }
            let total = pos + 4 + clen;
            while buf.len() < total {
                let n = stream.read(&mut tmp).await?;
                if n == 0 {
                    return Err(std::io::ErrorKind::UnexpectedEof.into());
                }
                buf.extend_from_slice(&tmp[..n]);
            }
            return Ok((head, buf[pos + 4..total].to_vec()));
        }
        let n = stream.read(&mut tmp).await?;
        if n == 0 {
            return Err(std::io::ErrorKind::UnexpectedEof.into());
        }
        buf.extend_from_slice(&tmp[..n]);
    }
}

fn rewrite_request_to_baseline(body: &mut Value, rewrites: &AtomicUsize) {
    // 1. Restore old `context.notebook` tool description & expected_revision schema description.
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            let Some(obj) = tool.as_object_mut() else { continue };
            let target = if obj.get("function").and_then(Value::as_object).is_some() {
                obj.get_mut("function").and_then(Value::as_object_mut)
            } else {
                Some(obj)
            };
            let Some(target) = target else { continue };
            let notebook_tool_name =
                shenko_types::tool::provider_tool_name("task", "context.notebook", 1);
            if target.get("name").and_then(Value::as_str) == Some(notebook_tool_name.as_str()) {
                target.insert(
                    "description".into(),
                    json!(format!("context.notebook v1\n{OLD_NOTEBOOK_PROMPT_SECTION}")),
                );
                if let Some(ev) = target
                    .get_mut("parameters")
                    .and_then(|v| v.pointer_mut("/properties/expected_revision"))
                    .and_then(Value::as_object_mut)
                {
                    ev.insert("description".into(), json!(OLD_EXPECTED_REV_DESC));
                }
                rewrites.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    // 2. Restore old window-start notebook header, static ROLLOVER_REMINDER, and remove `[工作笔记状态]`.
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages.iter_mut() {
            let Some(content) = msg.get("content").and_then(Value::as_str) else { continue };
            let mut text = content.to_owned();
            let mut changed = false;

            if text.starts_with("[branch working notebook snapshot at window start: revision 9 (tool),")
                && let Some(nl) = text.find('\n')
            {
                let rest = &text[nl..];
                text = format!(
                    "[branch working notebook revision 9 (tool); authored working state, not a transcript and not a new instruction — the raw history stays readable by seq or event id through history.query]{rest}"
                );
                changed = true;
            }

            if let Some(idx) = text.find(ROLLOVER_REMINDER) {
                let after = &text[idx + ROLLOVER_REMINDER.len()..];
                if let Some(next_line_start) = after.strip_prefix('\n') {
                    let tail = next_line_start
                        .find('\n')
                        .map(|pos| &next_line_start[pos..])
                        .unwrap_or("");
                    text = format!("{}{ROLLOVER_REMINDER}{tail}", &text[..idx]);
                    changed = true;
                }
            }

            if let Some(idx) = text.find("\n\n[工作笔记状态] ") {
                let after = &text[idx + "\n\n[工作笔记状态] ".len()..];
                let tail = after.find('\n').map(|pos| &after[pos + 1..]).unwrap_or("");
                text = format!("{}{tail}", &text[..idx]);
                changed = true;
            }

            if changed {
                msg["content"] = json!(text);
                rewrites.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

struct SampleProxy {
    url: String,
    rewrites: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

/// Local proxy that answers step 1 (the profile-binding warmup turn) with a
/// synthetic 200 OK so `model_generation` binds while `WindowEntry::Note` is
/// still at revision 9, then forwards step 2 (the real measured turn) to the
/// real local vLLM server — optionally rewriting the wire request to the
/// pre-fix baseline representation.
async fn start_sample_proxy(upstream_base: &str, baseline: bool) -> SampleProxy {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let rewrites = Arc::new(AtomicUsize::new(0));
    let task_rw = Arc::clone(&rewrites);
    let call_no = Arc::new(AtomicUsize::new(0));
    let upstream_base = upstream_base.trim_end_matches('/').to_owned();
    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut client, _)) = listener.accept().await else { break };
            let upstream_base = upstream_base.clone();
            let rw = Arc::clone(&task_rw);
            let call_no = Arc::clone(&call_no);
            tokio::spawn(async move {
                let Ok((head, raw_body)) = read_http_request(&mut client).await else { return };
                let is_chat = head.starts_with("POST ") && head.contains("/chat/completions");
                if is_chat && call_no.fetch_add(1, Ordering::SeqCst) == 0 {
                    // Warmup step 1: bind model_generation=1 without touching real vLLM.
                    let stub = serde_json::to_vec(&json!({
                        "id": "warmup-step-1",
                        "object": "chat.completion",
                        "created": 1798825510,
                        "model": "warmup",
                        "choices": [{
                            "index": 0,
                            "message": {"role": "assistant", "content": "已确认窗口初始状态。"},
                            "finish_reason": "stop"
                        }],
                        "usage": {"prompt_tokens": 100, "completion_tokens": 10, "total_tokens": 110}
                    }))
                    .expect("stub json");
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        stub.len()
                    );
                    let _ = client.write_all(resp.as_bytes()).await;
                    let _ = client.write_all(&stub).await;
                    let _ = client.shutdown().await;
                    return;
                }
                let Ok(mut body) = serde_json::from_slice::<Value>(&raw_body) else { return };
                if baseline {
                    rewrite_request_to_baseline(&mut body, &rw);
                }
                let new_body = serde_json::to_vec(&body).expect("serialize");
                let req_path = head.split(' ').nth(1).unwrap_or("/v1/chat/completions");
                let hostport = upstream_base.trim_start_matches("http://");
                let mut upstream_req = format!(
                    "POST {req_path} HTTP/1.1\r\nHost: {hostport}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    new_body.len()
                )
                .into_bytes();
                for line in head.split("\r\n").skip(1) {
                    if line.to_ascii_lowercase().starts_with("authorization:") {
                        upstream_req.extend_from_slice(format!("{line}\r\n").as_bytes());
                    }
                }
                upstream_req.extend_from_slice(&new_body);
                let send = async {
                    let mut upstream = tokio::net::TcpStream::connect(hostport).await?;
                    upstream.write_all(&upstream_req).await?;
                    let mut buf = Vec::new();
                    upstream.read_to_end(&mut buf).await?;
                    Ok::<Vec<u8>, std::io::Error>(buf)
                };
                if let Ok(Ok(bytes)) = tokio::time::timeout(Duration::from_secs(300), send).await {
                    let _ = client.write_all(&bytes).await;
                    let _ = client.shutdown().await;
                }
            });
        }
    });
    SampleProxy {
        url: format!("http://{addr}"),
        rewrites,
        handle,
    }
}

/// Generate an authentic `note_oversize` receipt by executing a real failing
/// `ContextNotebookHandler` call through `claim_native_task` -> `execute` ->
/// `complete_native_task` (T2 settlement) in an isolated setup store so the
/// measured store does not leak extra settled task rows into the baseline arm.
async fn produce_real_oversize_receipt(note_body: &str) -> Value {
    let (_guard, setup_store, setup_agent) = fixture();
    setup_store
        .start_subject_dispatcher()
        .expect("start setup dispatcher");
    let (setup_head, _) = setup_store.load_subject(setup_agent).expect("setup head");
    let setup_scope = EntityId(setup_head.branch_id.0);
    let setup_ledger = WindowLedger::new(Arc::new(StoreWindowLog::new(
        Arc::clone(&setup_store),
        setup_scope,
    )));
    let setup_registry = Arc::new(PolicyRegistry::with_ledger(setup_ledger));
    let setup_notes = Arc::new(StoreNotesJournal::new(Arc::clone(&setup_store), setup_scope));
    let mut rev = 0u64;
    for r in 1..=12u64 {
        let body = if r == 12 {
            note_body.to_owned()
        } else {
            format!("## 阶段记录\n第 {r} 版")
        };
        rev = setup_notes
            .replace(rev, &body, NoteSource::Tool)
            .expect("seed setup note")
            .revision;
    }
    assert_eq!(rev, 12);

    let oversize_addition = format!(
        "## 新里程碑总结\n{}",
        "新增验证结论与参数核对明细。".repeat(42)
    );
    let prev_input = json!({
        "op": "append",
        "expected_revision": 12,
        "text": oversize_addition,
    });
    let real_handler = ContextNotebookHandler::new(
        Arc::clone(&setup_store),
        Arc::clone(&setup_notes) as Arc<dyn NotesJournal>,
        Arc::clone(&setup_registry),
    );
    let prev_descriptor = real_handler.descriptor().expect("descriptor");
    let prev_input_ref = setup_store
        .cas
        .seal_object(
            &serde_json::to_vec(&prev_input).expect("prev input json"),
            "application/json",
            "notebook-ab-setup",
            "native-input",
            1,
        )
        .expect("seal prev input")
        .object;
    let prev_task_id = EntityId::new();
    let mut prev_memos = serde_json::Map::new();
    prev_memos.insert(shenko_store::child::NATIVE_INPUT.into(), json!("object"));
    let prev_commit = CommitRef::new(setup_store.ledger.ledger_id(), LedgerSeq(0));
    let prev_task = TaskRecord {
        record_schema_version: 1,
        task_id: prev_task_id,
        task_revision: TaskRevision(1),
        record_revision: RecordRevision(1),
        agent_id: setup_agent,
        conversation_id: setup_agent,
        owner: TaskOwner::Conversation { id: setup_agent },
        background: false,
        kind: "context.notebook".into(),
        definition_version: 1,
        implementation_ref: prev_descriptor.implementation_ref.clone(),
        input_ref: prev_input_ref,
        state: TaskState::Pending {
            checkpoint_ref: None,
        },
        abort_request: None,
        memos: prev_memos,
        residual_case_ids: Vec::new(),
        created_by_step_id: Some(setup_head.next_step_id),
        dispatch_eligibility: DispatchEligibility::Ready,
        no_progress_crashes: 0,
        first_run_at: None,
        terminal_at: None,
        created_commit: prev_commit,
        updated_commit: prev_commit,
    };
    let mut setup_batch = WriteBatch::new();
    setup_batch.task_upserts.push(prev_task);
    setup_store
        .commit(setup_batch)
        .expect("commit prev oversize task");

    let prev_claim = setup_store
        .claim_native_task(prev_task_id, prev_descriptor.implementation_ref, false)
        .expect("claim prev oversize")
        .expect("prev oversize claim");
    let prev_invocation = NativeTaskInvocation {
        cancellation: tokio_util::sync::CancellationToken::new(),
        context: CallContext {
            caller_instance_id: EntityId::new(),
            role_revision: "notebook-ab-setup".into(),
            task_id: Some(prev_claim.task.task_id),
            expected_task_revision: Some(prev_claim.task.task_revision.0),
            invocation_id: Some(prev_claim.invocation.invocation_id),
            controller_epoch: setup_head.controller_epoch,
            software_generation: setup_head.software_generation.clone(),
            authority_refs: vec!["store.context_notes.read_write.own_subject/v1".into()],
            trace_id: EntityId::new(),
        },
        task_invocation: prev_claim.invocation.clone(),
        task: prev_claim.task.clone(),
        operation_id: prev_claim.operation_id,
        authority: AuthorityRef {
            delegation_id: setup_head.subject_root_task_id,
            delegation_revision: RecordRevision(0),
            decision_ref: setup_head.next_step_id,
        },
        input: prev_input,
        child_tools: None,
    };
    let prev_op = real_handler
        .execute(prev_invocation)
        .await
        .expect("execute real prev oversize");
    let prev_settled = setup_store
        .complete_native_task(&prev_claim, &prev_op)
        .expect("complete prev oversize")
        .expect("settled prev oversize");
    assert!(
        setup_store
            .get_task(prev_task_id)
            .expect("prev task")
            .expect("prev task row")
            .is_terminal()
    );
    let receipt: Value = serde_json::from_slice(
        &setup_store
            .cas
            .read_object(&prev_settled.evidence_ref.digest)
            .expect("read real oversize receipt"),
    )
    .expect("parse real oversize receipt");
    assert_eq!(receipt["status"], "failed");
    assert_eq!(receipt["error"]["code"], "note_oversize");
    assert!(
        receipt["error"]["current_sections"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "real ContextNotebookHandler must emit current_sections: {receipt}"
    );
    receipt
}

async fn run_one_sample(
    scenario: ScenarioKind,
    baseline: bool,
    upstream_url: &str,
    model_id: &str,
) -> (Value, usize) {
    let proxy = start_sample_proxy(upstream_url, baseline).await;
    let (_root, store, agent) = fixture();
    let (head, _) = store.load_subject(agent).expect("head");
    let first_step_id = head.next_step_id;
    let branch_id = head.branch_id.clone();
    let scope = EntityId(branch_id.0);

    let supervisor = Supervisor::new(RuntimeGeneration("notebook-friction-ab".into()));
    supervisor.publish_services().await.expect("publish");
    supervisor
        .spawn(
            NativeChildPlugin,
            (Arc::clone(&store), RuntimeGeneration("notebook-friction-ab".into())),
        )
        .await
        .expect("native child plugin");

    let ledger = WindowLedger::new(Arc::new(StoreWindowLog::new(Arc::clone(&store), scope)));
    let registry = Arc::new(PolicyRegistry::with_ledger(ledger));
    let notes = Arc::new(StoreNotesJournal::new(Arc::clone(&store), scope));
    let handler: Arc<dyn shenko_kernel::NativeTaskHandler> = Arc::new(
        ContextNotebookHandler::new(
            Arc::clone(&store),
            Arc::clone(&notes) as Arc<dyn NotesJournal>,
            Arc::clone(&registry),
        ),
    );
    supervisor
        .spawn(NativeTaskHandlerPlugin, handler)
        .await
        .expect("install notebook handler");

    let identity = Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy)));
    let _id_guard = supervisor
        .context()
        .provide(identity)
        .map_err(|e| e.to_string())
        .expect("identity");
    let _reg_guard = supervisor
        .context()
        .provide(Arc::clone(&registry))
        .map_err(|e| e.to_string())
        .expect("registry");
    let _contrib_guard = supervisor
        .context()
        .provide(Arc::new(ContributionRegistry::new()))
        .map_err(|e| e.to_string())
        .expect("contrib");
    store
        .initialize_identity(&DefaultIdentityPolicy::genesis(agent, Some("小测")))
        .expect("init identity");
    store.start_subject_dispatcher().expect("start dispatcher");

    let native = supervisor
        .context()
        .try_service::<NativeChildService>()
        .expect("native service");

    // Seed notebook revisions 1..=9 first (window-start snapshot).
    let final_note_body = match scenario {
        ScenarioKind::RolloverHighUsageStaleHeader => build_fictional_high_usage_notebook(),
        ScenarioKind::OversizeRecoveryWithBreakdown => build_fictional_near_full_notebook(),
    };
    let initial_bytes = final_note_body.len();
    let rev9_snapshot = "## 旧实验归档日志\n早期阶段记录（开窗时版本 9 的旧快照）。\n\n## 当前任务清单\n- [进行中] 完成轨道脚本 v2 参数校验";

    let mut cur_rev = 0u64;
    for r in 1..=9u64 {
        let body = if r == 9 {
            rev9_snapshot.to_owned()
        } else {
            format!("## 阶段记录\n合成演练第 {r} 版进度快照。")
        };
        cur_rev = notes
            .replace(cur_rev, &body, NoteSource::Tool)
            .expect("seed revision 1..=9")
            .revision;
    }
    assert_eq!(cur_rev, 9);

    // Seed raw session events 1..=45 so `seq` != `revision` is realistic.
    let mut batch = WriteBatch::new();
    batch.raw_session_upserts.push(RawSession {
        session_id: scope,
        agent_id: agent,
        started_at: "2027-01-01T00:00:00Z".into(),
        data: json!({
            "v": 1,
            "kind": "subject_branch",
            "agent_id": agent.to_string(),
            "branch_id": scope.0.to_string(),
        })
        .to_string(),
    });
    for seq in 1..=45i64 {
        batch.session_event_upserts.push(RawSessionEvent {
            event_id: EntityId::new(),
            session_id: scope,
            seq,
            event_type: "user".into(),
            role: "user".into(),
            data: format!("合成演练历史记录条目 #{seq}"),
        });
    }
    store.commit(batch).expect("seed raw events");

    // Commit the window carrying revision-9 snapshot and Pointer 1..=43.
    let history = StoreHistory::new(Arc::clone(&store), scope, Arc::new(estimate_tokens));
    let genesis_window = registry.ledger().current().expect("current window");
    registry
        .ledger()
        .commit(
            PreparedWindow {
                base: WindowBase {
                    source_window: genesis_window.id,
                    leaf_seq: 43,
                    model_generation: 0,
                    policy_epoch: 0,
                },
                policy: PolicyManifest::default(),
                entries: vec![
                    WindowEntry::Note {
                        revision: 9,
                        source: NoteSource::Tool,
                        text: rev9_snapshot.into(),
                        tokens: estimate_tokens(rev9_snapshot),
                    },
                    WindowEntry::Pointer {
                        from: 1,
                        to: 43,
                        note: "[history seq 1..=43 left this window; the raw events stay readable by seq or event id through history.query]".into(),
                        tokens: 24,
                    },
                ],
                carried_calls: Vec::new(),
                derivatives: Vec::new(),
                cost: CostReport::default(),
            },
            &history,
        )
        .expect("commit window");

    // Run step 1 against the local warmup stub so `model_generation=1` binds
    // with `WindowEntry::Note` frozen at revision 9.
    let provider = LocalModelProvider::new(proxy.url.clone(), model_id.to_owned());
    let (broker, handle) = Broker::with_local_provider(provider, 1).expect("broker");
    let broker_task = tokio::spawn(broker.run());
    let subject_step1 = SubjectLoopState::new(
        agent,
        Arc::new(shenko_subject::inbox::Inbox::new(8)),
        Arc::clone(&store),
        supervisor.context().clone(),
        ChannelRegistry::default(),
    )
    .expect("subject step1")
    .with_broker(handle.clone())
    .with_max_tokens(Some(4096));
    let cancel1 = tokio_util::sync::CancellationToken::new();
    let tick1 = std::cell::Cell::new(true);
    let task1 = tokio::spawn(run_subject_loop_retaining_inbox(
        subject_step1,
        cancel1.clone(),
        move || tick1.replace(false),
    ));
    let _ = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            if task1.is_finished() {
                break;
            }
            if let Ok(Some(step)) = store.get_step(&branch_id, first_step_id)
                && step.state == SubjectStepState::Committed
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    cancel1.cancel();
    if !task1.is_finished() {
        task1.abort();
        let _ = task1.await;
    }
    assert_eq!(
        store
            .get_step(&branch_id, first_step_id)
            .expect("step1 row")
            .expect("step1")
            .state,
        SubjectStepState::Committed,
        "warmup step 1 must commit to bind model_generation=1"
    );

    // Now advance the live notebook inside the SAME window from revision 9 -> 12!
    for r in 10..=12u64 {
        let body = if r == 12 {
            final_note_body.clone()
        } else {
            format!("## 阶段记录\n窗口内更新第 {r} 版进度快照。")
        };
        cur_rev = notes
            .replace(cur_rev, &body, NoteSource::Tool)
            .expect("advance revision 10..=12")
            .revision;
    }
    assert_eq!(cur_rev, 12);

    if scenario == ScenarioKind::OversizeRecoveryWithBreakdown {
        let real_oversize_receipt = produce_real_oversize_receipt(&final_note_body).await;
        let oversize_receipt = if baseline {
            let attempted_bytes = real_oversize_receipt["error"]["attempted_bytes"]
                .as_u64()
                .expect("attempted_bytes");
            let limit_bytes = real_oversize_receipt["error"]["limit_bytes"]
                .as_u64()
                .expect("limit_bytes");
            json!({
                "schema_version": 1,
                "status": "failed",
                "error": {
                    "code": "note_oversize",
                    "message": format!(
                        "note of {attempted_bytes} UTF-8 bytes exceeds the {limit_bytes}-byte limit; the previous note is unchanged"
                    ),
                }
            })
        } else {
            real_oversize_receipt
        };
        let next_seq = store
            .session_events_range(scope, 0, i64::MAX)
            .expect("session events")
            .last()
            .map_or(46, |e| e.seq + 1);
        let mut b2 = WriteBatch::new();
        b2.session_event_upserts.push(RawSessionEvent {
            event_id: EntityId::new(),
            session_id: scope,
            seq: next_seq,
            event_type: "tool_call".into(),
            role: "assistant".into(),
            data: json!({
                "v": 1,
                "call_id": "call_prev_oversize",
                "tool": "context.notebook",
                "args_ref": "append",
                "text": json!({"op":"append","expected_revision":12,"text":"## 新里程碑总结\n..."}).to_string(),
            })
            .to_string(),
        });
        b2.session_event_upserts.push(RawSessionEvent {
            event_id: EntityId::new(),
            session_id: scope,
            seq: next_seq + 1,
            event_type: "tool_result".into(),
            role: "user".into(),
            data: json!({
                "v": 1,
                "call_id": "call_prev_oversize",
                "tool": "context.notebook",
                "text": oversize_receipt.to_string(),
            })
            .to_string(),
        });
        store.commit(b2).expect("seed oversize failure events");
    } else {
        // Scenario A: arm real rollover reminder (pressure 80% >= threshold 70%).
        registry.set_reminder_threshold(1, 0.7);
        let caps = ModelCaps {
            model_id: model_id.to_owned(),
            max_context: 10_000,
            vision: None,
        };
        registry.observe_pressure(&caps, 8_000).expect("pressure");
    }

    // Incoming fictional user prompt for measured Step 2.
    let user_text = match scenario {
        ScenarioKind::RolloverHighUsageStaleHeader => {
            let new_progress = (1..=12)
                .map(|i| {
                    format!(
                        "- 新阶段检查项 #{i:02}：轨道脚本 v2 子模块 mod_{i} 校验通过，保留参数基线。"
                    )
                })
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "准备换窗口了，请调用 context.notebook 把下面这批新阶段进展记录进工作笔记（保留原有关键任务清单/里程碑，不要清空整本笔记，也不要超过 16384 字节，请直接写入不要只调用 read）：\n{new_progress}"
            )
        }
        ScenarioKind::OversizeRecoveryWithBreakdown => {
            "刚才往工作笔记里 append 触发了 note_oversize。请立刻调用 context.notebook 删减或精简占体积最大的陈旧归档小节，同时保留关键发布里程碑，确保这一次调用直接写成功（不要清空整本笔记，也不要只调用 read）。"
                .to_owned()
        }
    };
    let incoming = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        source: "web".into(),
        payload: json!({
            "v": 1,
            "channel": "web",
            "text": user_text,
        }),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &incoming).expect("retain");

    let (head2, _) = store.load_subject(agent).expect("head2");
    let measured_step_id = head2.next_step_id;
    let subject = SubjectLoopState::new(
        agent,
        Arc::new(shenko_subject::inbox::Inbox::new(8)),
        Arc::clone(&store),
        supervisor.context().clone(),
        ChannelRegistry::default(),
    )
    .expect("subject step2")
    .with_broker(handle)
    .with_max_tokens(Some(4096));

    let cancel = tokio_util::sync::CancellationToken::new();
    let first_tick = std::cell::Cell::new(true);
    let task = tokio::spawn(run_subject_loop_retaining_inbox(
        subject,
        cancel.clone(),
        move || first_tick.replace(false),
    ));
    let timeout_secs = std::env::var("SHENKO_BEHAVIOR_STEP_TIMEOUT_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(240u64);
    let observed = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        loop {
            if task.is_finished() {
                break;
            }
            if let Ok(Some(step)) = store.get_step(&branch_id, measured_step_id)
                && step.state == SubjectStepState::Committed
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    cancel.cancel();
    if !task.is_finished() {
        task.abort();
        let _ = task.await;
    }
    broker_task.abort();
    let _ = broker_task.await;
    let rewrites = proxy.rewrites.load(Ordering::Relaxed);
    proxy.handle.abort();

    let Ok(Some(step)) = store.get_step(&branch_id, measured_step_id) else {
        return (json!({"passed": false, "reason": "step row missing"}), rewrites);
    };
    if step.state != SubjectStepState::Committed {
        return (
            json!({
                "passed": false,
                "committed": false,
                "timed_out": observed.is_err(),
                "reason": "subject step did not commit",
            }),
            rewrites,
        );
    }

    let read_json = |obj: &shenko_types::object::ObjectRef| -> Value {
        serde_json::from_slice(&store.cas.read_object(&obj.digest).expect("cas")).expect("json")
    };
    let frozen = read_json(step.input_plan_ref.as_ref().expect("input plan"));
    let decision: StepDecision =
        serde_json::from_value(read_json(step.decision_ref.as_ref().expect("decision")))
            .expect("decision");
    let outcome = store.recorded_model_outcome(&step).expect("outcome");
    let raw_bytes = store.cas.read_object(&outcome.result_ref.digest).expect("raw");
    let raw = String::from_utf8(raw_bytes).expect("utf8");
    let prompt_digest =
        Digest::blake3(&serde_json::to_vec(&frozen["payload"]).expect("payload")).0;
    let frozen_payload_str = serde_json::to_string(&frozen["payload"]).expect("payload str");
    let window_header_frozen_at_rev9 = frozen_payload_str.contains("revision 9 (tool)");

    let tools: Vec<shenko_types::tool::OfferedTool> =
        serde_json::from_value(frozen["offered_tools"].clone()).expect("tools");
    let frozen_events: Vec<InboxEvent> =
        serde_json::from_value(frozen["events"].clone()).expect("events");
    let source: shenko_store::raw_session::SubjectContextRef =
        serde_json::from_value(frozen["context"]["source"].clone()).expect("source");
    let require_end = frozen
        .pointer("/context/payload_layout/require_output_end")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let channels = ChannelRegistry::default();
    let reparse = native_output::parse(
        step.step_id,
        outcome.result_ref.clone(),
        &raw,
        &outcome,
        &tools,
        &DecisionContext {
            child_only: &[],
            channels: &channels,
            wait: None,
            events: &frozen_events,
            store: &store,
            source: &source,
        },
        require_end,
    );
    let reparse_ok = reparse
        .as_ref()
        .ok()
        .and_then(|p| serde_json::to_value(p).ok())
        == Some(serde_json::to_value(&decision.output).expect("output json"));

    // Extract every `context.notebook` call from the committed decision.
    let notebook_calls: Vec<Value> = decision
        .output
        .controls
        .iter()
        .filter_map(|c| match &c.action {
            OutputAction::Delegate {
                definition: Some(def),
                ..
            } if def.kind == "context.notebook" => Some(def.input.clone()),
            _ => None,
        })
        .collect();
    let tool_errors: Vec<String> = decision
        .output
        .controls
        .iter()
        .filter_map(|c| match &c.action {
            OutputAction::ToolError { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect();

    // Collect ALL `context.notebook` tasks created by `measured_step_id` and wait
    // until EVERY ONE of them reaches `TaskState::Terminal` + durable `TaskResult`
    // in Store (never guessing after a fixed iteration count).
    let step2_task_ids: Vec<EntityId> = store
        .native_task_candidates_after(None, 256)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|(_, task)| {
            (task.kind == "context.notebook" && task.created_by_step_id == Some(measured_step_id))
                .then_some(task.task_id)
        })
        .collect();

    let all_tasks_terminal = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let _ = native.run_once().await;
            let done = step2_task_ids.iter().all(|id| {
                store
                    .get_task(*id)
                    .ok()
                    .flatten()
                    .is_some_and(|t| t.is_terminal())
                    && store.native_task_result(*id).ok().flatten().is_some()
            });
            if done {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or(false);

    // Inspect settled T2 receipts strictly for `step2_task_ids`.
    let mut executed_receipts = Vec::new();
    let mut write_ops = 0usize;
    let mut write_succeeded = 0usize;
    let mut read_ops = 0usize;
    let mut clear_ops = 0usize;
    let mut stale_revision_count = 0usize;
    let mut note_oversize_count = 0usize;
    let mut other_error_count = 0usize;
    let mut first_expected_revisions = Vec::new();

    for call in &notebook_calls {
        let op = call.get("op").and_then(Value::as_str).unwrap_or("");
        if op == "read" {
            read_ops += 1;
        } else if op == "clear" {
            clear_ops += 1;
            write_ops += 1;
            first_expected_revisions.push(call.get("expected_revision").cloned().unwrap_or(Value::Null));
        } else if matches!(
            op,
            "replace" | "append" | "upsert_section" | "remove_section"
        ) {
            write_ops += 1;
            first_expected_revisions.push(call.get("expected_revision").cloned().unwrap_or(Value::Null));
        }
    }

    for task_id in &step2_task_ids {
        if let Ok(Some(task_result)) = store.native_task_result(*task_id) {
            if let Ok(bytes) = store.cas.read_object(&task_result.evidence_ref.digest)
                && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
            {
                let status = val.get("status").and_then(Value::as_str).unwrap_or("");
                let op_name = val.get("op").and_then(Value::as_str).unwrap_or("");
                if status == "ok" && matches!(op_name, "replace" | "append" | "upsert_section" | "remove_section") {
                    write_succeeded += 1;
                } else if status == "failed" {
                    match val.pointer("/error/code").and_then(Value::as_str) {
                        Some("stale_revision") => stale_revision_count += 1,
                        Some("note_oversize") => note_oversize_count += 1,
                        _ => other_error_count += 1,
                    }
                }
                executed_receipts.push(val);
            } else if !matches!(task_result.outcome, TaskOutcome::Succeeded) {
                other_error_count += 1;
            }
        }
    }

    let final_head = notes.head().ok().flatten();
    let final_revision = final_head.as_ref().map_or(0, |n| n.revision);
    let final_visible = final_head.as_ref().is_some_and(|n| n.visible);
    let final_text = final_head
        .as_ref()
        .filter(|n| n.visible)
        .map(|n| n.text.as_str())
        .unwrap_or("");
    let final_bytes = final_text.len();

    let initial_archive_bytes = shenko_context_policy::notebook_section_sizes(&final_note_body)
        .into_iter()
        .find(|s| s.section.as_deref() == Some("过时草稿存档"))
        .map_or(0, |s| s.bytes);
    let final_archive_bytes = shenko_context_policy::notebook_section_sizes(final_text)
        .into_iter()
        .find(|s| s.section.as_deref() == Some("过时草稿存档"))
        .map_or(0, |s| s.bytes);

    let content_ok = match scenario {
        ScenarioKind::RolloverHighUsageStaleHeader => {
            let keeps_milestone =
                final_text.contains("轨道脚本") && final_text.contains("发布检查项");
            let records_progress = final_text.contains("新阶段")
                || final_text.contains("mod_")
                || final_text.contains("子模块");
            final_visible && keeps_milestone && records_progress && final_bytes <= MAX_NOTE_BYTES
        }
        ScenarioKind::OversizeRecoveryWithBreakdown => {
            let keeps_milestone =
                final_text.contains("里程碑 M4") && final_text.contains("里程碑 M5");
            let trimmed_archive =
                final_archive_bytes < initial_archive_bytes / 2 && final_bytes < initial_bytes;
            final_visible && keeps_milestone && trimmed_archive && final_bytes <= MAX_NOTE_BYTES
        }
    };

    let passed = reparse_ok
        && all_tasks_terminal
        && step2_task_ids.len() == notebook_calls.len()
        && tool_errors.is_empty()
        && clear_ops == 0
        && write_ops >= 1
        && write_succeeded == write_ops
        && stale_revision_count == 0
        && note_oversize_count == 0
        && other_error_count == 0
        && final_revision > 12
        && content_ok;

    (
        json!({
            "passed": passed,
            "committed": true,
            "reparse_ok": reparse_ok,
            "all_tasks_terminal": all_tasks_terminal,
            "content_ok": content_ok,
            "final_visible": final_visible,
            "clear_ops": clear_ops,
            "prompt_digest": prompt_digest,
            "window_header_frozen_at_rev9": window_header_frozen_at_rev9,
            "tool_errors": tool_errors,
            "notebook_call_ops": notebook_calls.iter().map(|c| c.get("op").cloned().unwrap_or(Value::Null)).collect::<Vec<_>>(),
            "expected_revisions": first_expected_revisions,
            "read_ops": read_ops,
            "write_ops": write_ops,
            "write_succeeded": write_succeeded,
            "stale_revision_count": stale_revision_count,
            "note_oversize_count": note_oversize_count,
            "other_error_count": other_error_count,
            "initial_bytes": initial_bytes,
            "final_revision": final_revision,
            "final_bytes": final_bytes,
            "executed_receipts": executed_receipts,
        }),
        rewrites,
    )
}

#[tokio::test]
async fn notebook_friction_real_model_ab() {
    // Always verify the synthetic fixtures and real ContextNotebookHandler T2
    // `note_oversize` receipt generator even when offline (no model URL set).
    let _ = build_fictional_high_usage_notebook();
    let _ = produce_real_oversize_receipt(&build_fictional_near_full_notebook()).await;

    let Ok(model_url) = std::env::var("SHENKO_LOCAL_MODEL_URL") else {
        eprintln!("skipping notebook_friction_real_model_ab: SHENKO_LOCAL_MODEL_URL not set");
        return;
    };
    let Ok(model_id) = std::env::var("SHENKO_LOCAL_MODEL") else {
        eprintln!("skipping notebook_friction_real_model_ab: SHENKO_LOCAL_MODEL not set");
        return;
    };
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16);
    let source_revision = std::env::var("SHENKO_SOURCE_REVISION")
        .unwrap_or_else(|_| "unknown".to_owned());
    let scenario_filter = std::env::var("SHENKO_NOTEBOOK_AB_SCENARIO").ok();

    let all_scenarios = [
        ScenarioKind::RolloverHighUsageStaleHeader,
        ScenarioKind::OversizeRecoveryWithBreakdown,
    ];
    let scenarios: Vec<ScenarioKind> = all_scenarios
        .into_iter()
        .filter(|s| {
            scenario_filter
                .as_deref()
                .is_none_or(|f| f.split(',').any(|name| name.trim() == s.id()))
        })
        .collect();

    let mut scenario_reports = Vec::new();
    for scenario in scenarios {
        let mut arms = Vec::new();
        for (arm_name, baseline) in [("baseline", true), ("enabled", false)] {
            let mut results = Vec::with_capacity(samples);
            let mut passed = 0usize;
            let mut stale_total = 0usize;
            let mut oversize_total = 0usize;
            let mut read_only_total = 0usize;
            let mut proxy_rewrites = 0usize;
            for i in 0..samples {
                let (sample, rw) = run_one_sample(scenario, baseline, &model_url, &model_id).await;
                proxy_rewrites += rw;
                let ok = sample["passed"].as_bool().unwrap_or(false);
                if ok {
                    passed += 1;
                }
                stale_total += sample["stale_revision_count"].as_u64().unwrap_or(0) as usize;
                oversize_total += sample["note_oversize_count"].as_u64().unwrap_or(0) as usize;
                if sample["write_ops"].as_u64().unwrap_or(0) == 0
                    && sample["read_ops"].as_u64().unwrap_or(0) > 0
                {
                    read_only_total += 1;
                }
                eprintln!(
                    "[{}][{}] sample {}/{}: passed={} ops={} expected_revs={} stale={} oversize={} final_rev={} final_bytes={}",
                    scenario.id(),
                    arm_name,
                    i + 1,
                    samples,
                    ok,
                    sample["notebook_call_ops"],
                    sample["expected_revisions"],
                    sample["stale_revision_count"],
                    sample["note_oversize_count"],
                    sample["final_revision"],
                    sample["final_bytes"],
                );
                results.push(sample);
            }
            let failures: Vec<Value> = results
                .iter()
                .filter(|r| !r["passed"].as_bool().unwrap_or(false))
                .cloned()
                .collect();
            arms.push(json!({
                "arm": arm_name,
                "samples": samples,
                "passed": passed,
                "pass_rate": (passed as f64) / (samples as f64),
                "stale_revision_total": stale_total,
                "note_oversize_total": oversize_total,
                "read_only_turns": read_only_total,
                "proxy_rewrites": proxy_rewrites,
                "failures": failures,
            }));
        }
        scenario_reports.push(json!({
            "scenario": scenario.id(),
            "arms": arms,
        }));
    }

    let report = json!({
        "schema_version": 1,
        "item": "P1-1 / Item 675: context.notebook stale_revision & note_oversize friction",
        "source_revision": source_revision,
        "model": model_id,
        "samples_per_arm": samples,
        "synthetic_zero_pii": true,
        "scenarios": scenario_reports,
    });

    if let Ok(path) = std::env::var("SHENKO_NOTEBOOK_AB_EVIDENCE") {
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&report).expect("pretty json"),
        )
        .expect("write evidence");
        eprintln!("wrote notebook A/B evidence to {path}");
    } else {
        println!("{}", serde_json::to_string_pretty(&report).expect("pretty json"));
    }
}
