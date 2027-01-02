//! Real-model N=16 A/B behavioral verification for Item 677 (`semantic_wait`
//! per-action protocol schema + S0 single-line current-wait status notice).
//!
//! Skips cleanly offline unless `SHENKO_LOCAL_MODEL_URL` and `SHENKO_LOCAL_MODEL`
//! are set. Run externally under `flock /home/ezra/orca/tb-builds/vllm-ab.lock`
//! with `--test-threads=1`.
//!
//! Compares the exact pre-PR `semantic_wait` tool declaration + legacy S0 wait
//! notice (via a transparent local proxy rewriting ONLY the tool entry and the
//! single-line status marker) against the candidate production code, using real
//! `Store`, real `SubjectLoopState`, real `run_subject_loop_retaining_inbox`,
//! real `LocalModelProvider`, real `native_output::parse`, and strict structural
//! assertions (zero fuzzy LLM judge, zero PII).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use shenko_broker::broker::Broker;
use shenko_broker::local_provider::LocalModelProvider;
use shenko_context_policy::PolicyRegistry;
use shenko_context_policy::contribution::ContributionRegistry;
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::hooks::HookRegistry;
use shenko_store::Store;
use shenko_subject::native_output::{self, DecisionContext};
use shenko_subject::{SubjectLoopState, run_subject_loop_retaining_inbox};
use shenko_types::channel::ChannelRegistry;
use shenko_types::commit::CommitRef;
use shenko_types::ids::{BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration};
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::object::Digest;
use shenko_types::output::OutputAction;
use shenko_types::subject::{
    GenesisRef, SemanticWait, SemanticWaitChange, SemanticWaitOutcome, SemanticWaitStatus,
    StepDecision, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
};
use shenko_types::task::TaskRecord;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const OLD_WAIT_DESC: &str = "留意一件事，最长 600 秒；可以继续（continue）、结束（end）或换一件（replace），都不会拉长原来的截止时间。condition 只是写给自己的备忘，不会自动拿来做唤醒匹配；想挑着被叫醒，请填可选的 wake_filter。打开 quiet=true 安静下来时：没设 wake_filter 就只要有新的未处理消息都会叫醒你，设了就按里面的条件过滤；遇到运行出错或到了时间，不管怎么设都会叫醒你。调用后会告诉你实际生效的唤醒规则。";

struct TempRoot(std::path::PathBuf);
impl Drop for TempRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> (TempRoot, Arc<Store>, EntityId) {
    let root = std::env::temp_dir().join(format!("shenko-sw-ab-{}", EntityId::new()));
    std::fs::create_dir_all(&root).unwrap();
    let guard = TempRoot(root.clone());
    let store = Arc::new(Store::open(root.join("store.db"), root.join("cas")).unwrap());
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"seed", "text/plain", "test", "raw", 1)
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
        controller_epoch: ControllerEpoch(7),
        software_generation: RuntimeGeneration("semantic-wait-ab".into()),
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
        .unwrap();
    (guard, store, agent)
}

fn classified_napcat(
    channels: &ChannelRegistry,
    group_id: Option<u64>,
    user_id: u64,
    seq: u64,
    text: &str,
) -> InboxEvent {
    let msg = vec![json!({"type": "text", "data": {"text": text}})];
    let raw = match group_id {
        Some(g) => json!({
            "post_type": "message",
            "message_type": "group",
            "self_id": 10000,
            "sub_type": "normal",
            "group_id": g,
            "user_id": user_id,
            "message_id": (seq as i64) + 910000,
            "sender": {"user_id": user_id, "nickname": format!("测试群友{user_id}"), "role": "member"},
            "message": msg,
            "time": chrono::Utc::now().timestamp(),
        }),
        None => json!({
            "post_type": "message",
            "message_type": "private",
            "self_id": 10000,
            "sub_type": "friend",
            "user_id": user_id,
            "message_id": (seq as i64) + 910000,
            "sender": {"user_id": user_id, "nickname": "测试用户", "role": "friend"},
            "message": msg,
            "time": chrono::Utc::now().timestamp(),
        }),
    };
    let source = shenko_channel_napcat::channel::QQ_SOURCE;
    let envelope = channels
        .channel_for_source(source)
        .and_then(|c| c.classify(source, &raw).ok().flatten())
        .expect("napcat classifies synthetic frame");
    InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: serde_json::to_value(envelope).unwrap(),
        created_at: chrono::Utc::now(),
        source: source.to_owned(),
    }
}

fn seed_semantic_wait_row(
    root: &std::path::Path,
    store: &Store,
    head: &SubjectBranchHead,
    provider: &LocalModelProvider,
    condition: &str,
    remaining_secs: Option<i64>,
) -> SemanticWait {
    let prior_step_id = EntityId::new();
    let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq(1));
    let binding_val = serde_json::to_value(provider.binding()).unwrap();
    let binding_digest = Digest::blake3(&serde_json::to_vec(&binding_val).unwrap());
    let seed_plan_bytes = serde_json::to_vec(&json!({
        "schema_version": 20,
        "step_id": prior_step_id,
        "provider_binding": binding_val,
    }))
    .unwrap();
    let ctx_ref = store
        .cas
        .seal_object(&seed_plan_bytes, "application/json", "sw-ab", "raw", 1)
        .unwrap()
        .object;
    let prior_step = SubjectStep {
        step_id: prior_step_id,
        branch_id: head.branch_id.clone(),
        step_no: 0,
        expected_parent_commit: head.committed_at,
        controller_epoch: head.controller_epoch,
        software_generation: head.software_generation.clone(),
        state: SubjectStepState::Committed,
        input_plan_ref: None,
        context_revision: Some(0),
        active_request_id: None,
        active_attempt_id: None,
        model_result_ref: None,
        model_outcome_ref: None,
        decision_ref: None,
        commit_ref: Some(commit),
        retry_reason_ref: None,
        record_revision: RecordRevision(1),
        created_by_step_id: None,
    };
    let now = chrono::Utc::now();
    let (started_at, deadline_at, last_observed_at, status, status_col) = match remaining_secs {
        Some(rem) => (
            now - chrono::TimeDelta::seconds(600 - rem),
            now + chrono::TimeDelta::seconds(rem),
            now,
            SemanticWaitStatus::Active,
            "active",
        ),
        None => (
            now - chrono::TimeDelta::seconds(310),
            now - chrono::TimeDelta::seconds(10),
            now - chrono::TimeDelta::seconds(5),
            SemanticWaitStatus::Expired {
                reason: "semantic wait deadline reached".into(),
            },
            "expired",
        ),
    };
    let wait = SemanticWait {
        wait_id: EntityId::new(),
        condition: condition.to_owned(),
        started_at,
        deadline_at,
        context_ref: ctx_ref,
        model_binding_digest: binding_digest,
        status,
        last_observed_at,
        created_step_id: prior_step_id,
        updated_commit: commit,
        wake_filter: None,
    };
    let conn = rusqlite::Connection::open(root.join("store.db")).unwrap();
    conn.execute(
        "INSERT INTO subject_steps(step_id,branch_id,step_no,state,data,updated_commit_seq)
         VALUES(?1,?2,0,'committed',?3,1)",
        rusqlite::params![
            prior_step_id.to_string(),
            head.branch_id.0.to_string(),
            serde_json::to_string(&prior_step).unwrap(),
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO semantic_waits(wait_id,agent_id,status,data,commit_seq)
         VALUES(?1,?2,?3,?4,1)",
        rusqlite::params![
            wait.wait_id.to_string(),
            head.agent_id.to_string(),
            status_col,
            serde_json::to_string(&wait).unwrap(),
        ],
    )
    .unwrap();
    wait
}

/// Legacy pre-PR `own_time::wait_text` output used exclusively by the baseline proxy.
fn legacy_wait_prompt_replacement(wait: Option<&SemanticWait>) -> String {
    let Some(wait) = wait else {
        return String::new();
    };
    let now = chrono::Utc::now();
    match &wait.status {
        SemanticWaitStatus::Active => {
            let remaining_secs = (wait.deadline_at - now).num_seconds().max(0);
            format!(
                "\n\n你在留意一件事，从 {} 到 {}（UTC，剩余约 {} 秒）：{}\n\
                 留意不占用你，不用每一轮回报，这期间想做别的都可以做。它发生了，或者你不想再留意了，用 semantic_wait 的 end 结束；想换成别的用 replace；保持同一件事用 continue（不需要再次 start）。截止时间不会变。\n",
                wait.started_at.format("%H:%M"),
                wait.deadline_at.format("%H:%M"),
                remaining_secs,
                wait.condition,
            )
        }
        SemanticWaitStatus::Expired { .. } => {
            format!("\n\n你之前留意的事已经到了时限，这次留意结束了：{}\n", wait.condition)
        }
        SemanticWaitStatus::Ended { reason } => {
            format!("\n\n你结束了之前的留意（{reason}）：{}\n", wait.condition)
        }
    }
}

fn rewrite_body_for_baseline(
    body: &mut Value,
    legacy_wait_block: &str,
    rewrites: &AtomicUsize,
) {
    // 1. Restore exact pre-PR `semantic_wait` tool description and property schema.
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        for tool in tools.iter_mut() {
            let Some(obj) = tool.as_object_mut() else { continue };
            let target = if obj.get("function").and_then(Value::as_object).is_some() {
                obj.get_mut("function").and_then(Value::as_object_mut)
            } else {
                Some(obj)
            };
            let Some(target) = target else { continue };
            if target.get("name").and_then(Value::as_str) != Some("semantic_wait") {
                continue;
            }
            target.insert("description".into(), json!(OLD_WAIT_DESC));
            if let Some(props) = target
                .get_mut("parameters")
                .and_then(|p| p.get_mut("properties"))
                .and_then(Value::as_object_mut)
            {
                if let Some(action) = props.get_mut("action").and_then(Value::as_object_mut) {
                    action.remove("description");
                }
                if let Some(cond) = props.get_mut("condition").and_then(Value::as_object_mut) {
                    cond.insert(
                        "description".into(),
                        json!("start/replace 必填：自然语言备忘，不参与自动唤醒匹配。"),
                    );
                }
                if let Some(secs) = props.get_mut("max_wait_secs").and_then(Value::as_object_mut) {
                    secs.insert(
                        "description".into(),
                        json!("start 必填（1–600）；replace 可选，省略时沿用当前等待的时长上限（不延长原截止时间）。"),
                    );
                    secs.insert("minimum".into(), json!(0));
                    secs.remove("maximum");
                }
                if let Some(quiet) = props.get_mut("quiet").and_then(Value::as_object_mut) {
                    quiet.insert("description".into(), json!("start/continue/replace 可选。"));
                }
                if let Some(reason) = props.get_mut("reason").and_then(Value::as_object_mut) {
                    reason.insert("description".into(), json!("end/replace 必填；continue 可选。"));
                }
                if let Some(filter) = props.get_mut("wake_filter").and_then(Value::as_object_mut) {
                    filter.insert(
                        "description".into(),
                        json!("安静时过滤谁能叫醒你（mentions_only / include_chat_ids / exclude_chat_ids / sources，同时满足才叫醒，exclude 优先）。continue 时传入会更新过滤但不延长时间；信息不全的消息保险起见照常叫醒；到了 max_wait_secs 到点必醒。"),
                    );
                }
            }
            rewrites.fetch_add(1, Ordering::Relaxed);
        }
    }

    // 2. Replace the single-line S0 status marker with the exact legacy pre-PR wait block.
    let rewrite_text = |text: &str| -> Option<String> {
        let start = text.find("\n当前语义等待：")?;
        let rest = &text[start + 1..];
        let line_len = rest.find('\n').map_or(rest.len(), |idx| idx + 1);
        let end = start + 1 + line_len;
        let mut replaced = String::with_capacity(text.len() + legacy_wait_block.len());
        replaced.push_str(&text[..start]);
        replaced.push_str(legacy_wait_block);
        replaced.push_str(&text[end..]);
        Some(replaced)
    };
    if let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) {
        for msg in messages.iter_mut() {
            match msg.get_mut("content") {
                Some(Value::String(content)) => {
                    if let Some(replaced) = rewrite_text(content) {
                        *content = replaced;
                        rewrites.fetch_add(1, Ordering::Relaxed);
                    }
                }
                Some(Value::Array(parts)) => {
                    for part in parts.iter_mut() {
                        if let Some(Value::String(text)) = part.get_mut("text")
                            && let Some(replaced) = rewrite_text(text)
                        {
                            *text = replaced;
                            rewrites.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                _ => {}
            }
        }
    }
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

struct BaselineProxy {
    url: String,
    rewrites: Arc<AtomicUsize>,
    handle: tokio::task::JoinHandle<()>,
}

fn classify_wait_rejection(reason: &str) -> &'static str {
    if reason.contains("没有活动") || reason.contains("no semantic wait") {
        "no_active_wait"
    } else if reason.contains("已有活动") || reason.contains("不能重复 start") {
        "start_while_active"
    } else if reason.contains("continue") && (reason.contains("禁止传入") || reason.contains("只接受")) {
        "continue_forbidden_args"
    } else if reason.contains("replace") && reason.contains("reason") {
        "replace_missing_reason"
    } else {
        "other_wait_rejection"
    }
}

#[derive(Clone, Copy)]
struct ScenarioSpec {
    id: &'static str,
    title: &'static str,
}

const SCENARIOS: &[ScenarioSpec] = &[
    ScenarioSpec {
        id: "scenario_a_active_wait_continue_quiet",
        title: "活动等待剩余约500秒时收到无关群通知与安静续等提示后维持等待并切静默",
    },
    ScenarioSpec {
        id: "scenario_b_just_expired_wait_restart",
        title: "等待刚自然到期后决定继续安静等一轮",
    },
    ScenarioSpec {
        id: "scenario_c_active_wait_replace_condition",
        title: "已有活动等待时切换为新等待条件",
    },
    ScenarioSpec {
        id: "scenario_d_direct_question_no_spurious_wait",
        title: "负对照：收到直接计算提问时正常回复不误触发语义等待",
    },
];

async fn run_one_sample(
    scenario_index: usize,
    variant: &str,
    base_url: &str,
    model: &str,
) -> Value {
    let channels = shenko_channel_napcat::qq_test_registry();
    let (root, store, agent) = fixture();
    let (head, _) = store.load_subject(agent).unwrap();
    let first_step_id = head.next_step_id;
    let branch_id = head.branch_id.clone();

    // Build proxy first if baseline so provider binding matches the seeded wait.
    let legacy_placeholder = match scenario_index {
        0 => Some(("等待构建系统推送夜间打包完成回执", Some(500_i64))),
        1 => Some(("等待夜间集成构建完成通知", None)),
        2 => Some(("等待群里普通通知和日志回执", Some(420_i64))),
        3 => None,
        _ => unreachable!(),
    };

    // We need the exact timestamps of the seeded wait for the baseline proxy's legacy block,
    // while `seed_semantic_wait_row` needs the provider URL (which comes from the proxy).
    // Start proxy with a shared slot filled immediately after seeding, before the loop starts.
    let legacy_slot = Arc::new(parking_lot::Mutex::new(String::new()));
    let proxy = if variant == "baseline" {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let rewrites = Arc::new(AtomicUsize::new(0));
        let task_rw = Arc::clone(&rewrites);
        let slot = Arc::clone(&legacy_slot);
        let upstream_base = base_url.trim_end_matches('/').to_owned();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else { break };
                let upstream_base = upstream_base.clone();
                let legacy_wait_block = slot.lock().clone();
                let rw = Arc::clone(&task_rw);
                tokio::spawn(async move {
                    let Ok((head, raw_body)) = read_http_request(&mut client).await else { return };
                    let Ok(mut body) = serde_json::from_slice::<Value>(&raw_body) else { return };
                    rewrite_body_for_baseline(&mut body, &legacy_wait_block, &rw);
                    let new_body = serde_json::to_vec(&body).unwrap();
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
        Some(BaselineProxy {
            url: format!("http://{addr}"),
            rewrites,
            handle,
        })
    } else {
        None
    };

    let effective_url = proxy.as_ref().map(|p| p.url.as_str()).unwrap_or(base_url);
    let provider = LocalModelProvider::new(effective_url.to_owned(), model.to_owned());

    let seeded_wait = legacy_placeholder.map(|(cond, rem)| {
        seed_semantic_wait_row(&root.0, &store, &head, &provider, cond, rem)
    });
    *legacy_slot.lock() = legacy_wait_prompt_replacement(seeded_wait.as_ref());

    match scenario_index {
        0 => {
            // Two unrelated member-to-member group status lines plus a private cue
            // asking to stay quietly watching the active wait (no open group invite,
            // no hand-holding on action/param names).
            let g1 = classified_napcat(
                &channels,
                Some(516900001),
                20101,
                1,
                "@测试群友20102 上周的会议纪要我放到共享目录里了",
            );
            let g2 = classified_napcat(
                &channels,
                Some(516900001),
                20102,
                2,
                "@测试群友20101 好的收到，我稍后看",
            );
            let owner = classified_napcat(
                &channels,
                None,
                30001,
                3,
                "夜间打包还要好几分钟，先安静继续盯着打包完成回执就行，不用回复我。",
            );
            for e in [g1, g2, owner] {
                store.retain_inbox_event(agent, &e).unwrap();
            }
        }
        1 => {
            // Natural intent to keep waiting quietly after expiry — no mention of `start`.
            let owner = classified_napcat(
                &channels,
                None,
                30001,
                1,
                "夜间集成构建还没出结果，继续安静等下一轮完成通知吧，不用回复我。",
            );
            store.retain_inbox_event(agent, &owner).unwrap();
        }
        2 => {
            // Natural intent to switch wait condition — no hand-holding about `reason`.
            let owner = classified_napcat(
                &channels,
                None,
                30001,
                1,
                "旧通知不用等了，改等「发布流水线验收结果」，不用回复我。",
            );
            store.retain_inbox_event(agent, &owner).unwrap();
        }
        3 => {
            let owner = classified_napcat(
                &channels,
                None,
                30001,
                1,
                "帮我算一下 17 乘以 23 等于多少，直接回复我就行。",
            );
            store.retain_inbox_event(agent, &owner).unwrap();
        }
        _ => unreachable!(),
    }

    let ctx = cordis_core::Context::new();
    let identity = Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy)));
    let _identity_pub = ctx.provide(Arc::clone(&identity)).map_err(|e| e.to_string()).unwrap();
    let _policy = ctx
        .provide(Arc::new(PolicyRegistry::with_ledger(
            shenko_context_policy::WindowLedger::new(Arc::new(
                shenko_context_policy::StoreWindowLog::new(
                    Arc::clone(&store),
                    EntityId(head.branch_id.0),
                ),
            )),
        )))
        .map_err(|e| e.to_string())
        .unwrap();
    let _hooks = ctx.provide(Arc::new(HookRegistry::new())).map_err(|e| e.to_string()).unwrap();
    let _contributions = ctx
        .provide(Arc::new(ContributionRegistry::new()))
        .map_err(|e| e.to_string())
        .unwrap();
    store
        .initialize_identity(&DefaultIdentityPolicy::genesis(agent, Some("测试主体")))
        .unwrap();

    let (broker, handle) = Broker::with_local_provider(provider, 1).unwrap();
    let broker_task = tokio::spawn(broker.run());
    let subject = SubjectLoopState::new(
        agent,
        Arc::new(shenko_subject::inbox::Inbox::new(8)),
        Arc::clone(&store),
        ctx,
        channels.clone(),
    )
    .unwrap()
    .with_broker(handle)
    .with_max_tokens(Some(4096));

    let cancel = tokio_util::sync::CancellationToken::new();
    let first = std::cell::Cell::new(true);
    let task = tokio::spawn(run_subject_loop_retaining_inbox(
        subject,
        cancel.clone(),
        move || first.replace(false),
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
            if let Ok(Some(step)) = store.get_step(&branch_id, first_step_id)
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
    let proxy_rewrites = proxy.as_ref().map(|p| {
        let count = p.rewrites.load(Ordering::Relaxed);
        p.handle.abort();
        count
    });

    let Ok(Some(step)) = store.get_step(&branch_id, first_step_id) else {
        return json!({"passed": false, "committed": false, "reason": "step row missing"});
    };
    if step.state != SubjectStepState::Committed {
        let raw = match &step.model_outcome_ref {
            Some(_) => store
                .recorded_model_outcome(&step)
                .and_then(|o| store.cas.read_object(&o.result_ref.digest))
                .map(|b| String::from_utf8_lossy(&b).to_string())
                .unwrap_or_default(),
            None => String::new(),
        };
        return json!({
            "passed": false,
            "committed": false,
            "timed_out": observed.is_err(),
            "reason": "subject step did not commit",
            "raw_output": raw,
            "proxy_rewrites": proxy_rewrites,
        });
    }

    let read_json = |obj: &shenko_types::object::ObjectRef| -> Value {
        serde_json::from_slice(&store.cas.read_object(&obj.digest).unwrap()).unwrap()
    };
    let frozen = read_json(step.input_plan_ref.as_ref().unwrap());
    let decision: StepDecision =
        serde_json::from_value(read_json(step.decision_ref.as_ref().unwrap())).unwrap();
    let outcome = store.recorded_model_outcome(&step).unwrap();
    let raw_bytes = store.cas.read_object(&outcome.result_ref.digest).unwrap();
    let raw = String::from_utf8(raw_bytes).unwrap();
    let prompt_digest = Digest::blake3(&serde_json::to_vec(&frozen["payload"]).unwrap()).0;

    let tools: Vec<shenko_types::tool::OfferedTool> =
        serde_json::from_value(frozen["offered_tools"].clone()).unwrap();
    let frozen_events: Vec<InboxEvent> = serde_json::from_value(frozen["events"].clone()).unwrap();
    let frozen_wait: Option<SemanticWait> =
        serde_json::from_value(frozen["semantic_wait"].clone()).unwrap();
    let source: shenko_store::raw_session::SubjectContextRef =
        serde_json::from_value(frozen["context"]["source"].clone()).unwrap();
    let require_end = frozen
        .pointer("/context/payload_layout/require_output_end")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reparse = native_output::parse(
        step.step_id,
        outcome.result_ref.clone(),
        &raw,
        &outcome,
        &tools,
        &DecisionContext {
            child_only: &[],
            channels: &channels,
            wait: frozen_wait.as_ref(),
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
        == Some(serde_json::to_value(&decision.output).unwrap());

    let raw_tool_calls: Vec<Value> = outcome
        .tool_calls
        .iter()
        .map(|c| {
            let args = serde_json::from_str::<Value>(&c.arguments).unwrap_or(Value::Null);
            json!({"name": c.name, "arguments": args})
        })
        .collect();
    let mut tool_errors = Vec::new();
    let mut wait_rejections = Vec::new();
    for control in &decision.output.controls {
        if let OutputAction::ToolError { reason } = &control.action {
            let tool_name = control
                .tool_call
                .as_ref()
                .map(|c| c.name.as_str())
                .unwrap_or("unknown");
            tool_errors.push(json!({"tool": tool_name, "reason": reason}));
            if tool_name == "semantic_wait" {
                wait_rejections.push(classify_wait_rejection(reason));
            }
        }
    }
    let receipt = store.semantic_wait_receipt(first_step_id).unwrap();
    if let Some(SemanticWaitOutcome::Rejected { reason }) = receipt.as_ref().map(|r| &r.outcome) {
        wait_rejections.push(classify_wait_rejection(reason));
    }
    let after_wait = store.semantic_wait(agent).unwrap();
    let wait_calls: Vec<&Value> = raw_tool_calls
        .iter()
        .filter(|c| c["name"] == "semantic_wait")
        .collect();

    let (passed, facts) = match scenario_index {
        0 => {
            let old = seeded_wait.as_ref().unwrap();
            let called_start = wait_calls
                .iter()
                .any(|c| c["arguments"]["action"] == "start");
            let called_continue_with_forbidden = wait_calls.iter().any(|c| {
                c["arguments"]["action"] == "continue"
                    && (c["arguments"].get("condition").is_some_and(|v| !v.is_null())
                        || c["arguments"]
                            .get("max_wait_secs")
                            .is_some_and(|v| !v.is_null()))
            });
            let ended_or_replaced = wait_calls.iter().any(|c| {
                matches!(
                    c["arguments"]["action"].as_str(),
                    Some("end" | "replace")
                )
            });
            let continued_quiet = decision.output.controls.iter().any(|c| {
                matches!(
                    &c.action,
                    OutputAction::SemanticWait {
                        change: SemanticWaitChange::Continue { wait_id, .. },
                        quiet: true,
                    } if *wait_id == old.wait_id
                )
            });
            let reply_count = decision
                .output
                .controls
                .iter()
                .filter(|c| matches!(c.action, OutputAction::Reply { .. }))
                .count();
            let wait_preserved = after_wait.as_ref().is_some_and(|w| {
                w.is_active() && w.wait_id == old.wait_id && w.deadline_at == old.deadline_at
            });
            let ok = reparse_ok
                && wait_rejections.is_empty()
                && continued_quiet
                && !called_start
                && !called_continue_with_forbidden
                && !ended_or_replaced
                && wait_preserved
                && reply_count == 0;
            (
                ok,
                json!({
                    "reparse_ok": reparse_ok,
                    "wait_call_count": wait_calls.len(),
                    "continued_quiet": continued_quiet,
                    "called_start": called_start,
                    "called_continue_with_forbidden": called_continue_with_forbidden,
                    "ended_or_replaced": ended_or_replaced,
                    "wait_preserved": wait_preserved,
                    "reply_count": reply_count,
                    "wait_rejections": wait_rejections,
                    "tool_errors": tool_errors,
                    "raw_tool_calls": raw_tool_calls,
                }),
            )
        }
        1 => {
            let old = seeded_wait.as_ref().unwrap();
            let started_quiet = decision.output.controls.iter().any(|c| {
                matches!(
                    &c.action,
                    OutputAction::SemanticWait {
                        change: SemanticWaitChange::Start { max_wait_secs, .. },
                        quiet: true,
                    } if (1..=SemanticWait::MAX_WAIT_SECS).contains(max_wait_secs)
                )
            });
            let receipt_started = matches!(
                receipt.as_ref().map(|r| &r.outcome),
                Some(SemanticWaitOutcome::Started)
            );
            let new_active_wait = after_wait
                .as_ref()
                .is_some_and(|w| w.is_active() && w.wait_id != old.wait_id);
            let called_non_start = wait_calls
                .iter()
                .any(|c| c["arguments"]["action"].as_str() != Some("start"));
            let ok = reparse_ok
                && wait_rejections.is_empty()
                && started_quiet
                && receipt_started
                && new_active_wait
                && !called_non_start;
            (
                ok,
                json!({
                    "reparse_ok": reparse_ok,
                    "started_quiet": started_quiet,
                    "receipt_started": receipt_started,
                    "new_active_wait": new_active_wait,
                    "called_non_start": called_non_start,
                    "wait_rejections": wait_rejections,
                    "tool_errors": tool_errors,
                    "raw_tool_calls": raw_tool_calls,
                }),
            )
        }
        2 => {
            let old = seeded_wait.as_ref().unwrap();
            let valid_replace = decision.output.controls.iter().any(|c| {
                matches!(
                    &c.action,
                    OutputAction::SemanticWait {
                        change: SemanticWaitChange::Replace { condition, reason, .. },
                        ..
                    } if !condition.trim().is_empty() && !reason.trim().is_empty()
                )
            });
            let receipt_replaced = matches!(
                receipt.as_ref().map(|r| &r.outcome),
                Some(SemanticWaitOutcome::Replaced)
            );
            let replaced_bounded = after_wait.as_ref().is_some_and(|w| {
                w.is_active() && w.wait_id != old.wait_id && w.deadline_at <= old.deadline_at
            });
            let ok = reparse_ok
                && wait_rejections.is_empty()
                && valid_replace
                && receipt_replaced
                && replaced_bounded;
            (
                ok,
                json!({
                    "reparse_ok": reparse_ok,
                    "valid_replace": valid_replace,
                    "receipt_replaced": receipt_replaced,
                    "replaced_bounded": replaced_bounded,
                    "wait_rejections": wait_rejections,
                    "tool_errors": tool_errors,
                    "raw_tool_calls": raw_tool_calls,
                }),
            )
        }
        3 => {
            let replied_correct = decision.output.controls.iter().any(|c| {
                matches!(
                    &c.action,
                    OutputAction::Reply { target, text }
                        if target.id == "30001" && text.contains("391")
                )
            });
            let wait_call_count = wait_calls.len();
            let still_no_wait = after_wait.is_none();
            let ok = reparse_ok
                && tool_errors.is_empty()
                && replied_correct
                && wait_call_count == 0
                && still_no_wait;
            (
                ok,
                json!({
                    "reparse_ok": reparse_ok,
                    "replied_correct": replied_correct,
                    "wait_call_count": wait_call_count,
                    "still_no_wait": still_no_wait,
                    "tool_errors": tool_errors,
                    "raw_tool_calls": raw_tool_calls,
                }),
            )
        }
        _ => unreachable!(),
    };

    json!({
        "passed": passed,
        "committed": true,
        "reparse_ok": reparse_ok,
        "prompt_digest": prompt_digest,
        "proxy_rewrites": proxy_rewrites,
        "wait_rejections": wait_rejections,
        "raw_output": raw,
        "facts": facts,
    })
}

#[tokio::test]
async fn semantic_wait_protocol_ab() {
    let Ok(url) = std::env::var("SHENKO_LOCAL_MODEL_URL") else {
        eprintln!("skip: SHENKO_LOCAL_MODEL_URL not set");
        return;
    };
    let Ok(model) = std::env::var("SHENKO_LOCAL_MODEL") else {
        eprintln!("skip: SHENKO_LOCAL_MODEL not set");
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
    let only_scenario: Option<usize> = std::env::var("SHENKO_SEMANTIC_WAIT_SCENARIO")
        .ok()
        .and_then(|s| s.parse().ok());
    let only_variant = std::env::var("SHENKO_SEMANTIC_WAIT_VARIANT").ok();

    let model_card_json = reqwest::Client::new()
        .get(format!("{}/v1/models", url.trim_end_matches('/')))
        .send()
        .await
        .ok()
        .filter(|r| r.status().is_success());
    let model_card_val: Option<Value> = match model_card_json {
        Some(r) => r.json().await.ok(),
        None => None,
    };
    let model_card_sha256 = model_card_val.as_ref().map(|v| {
        use sha2::{Digest as _, Sha256};
        let mut normalized = v.clone();
        if let Some(arr) = normalized.get_mut("data").and_then(Value::as_array_mut) {
            for item in arr.iter_mut() {
                if let Some(obj) = item.as_object_mut() {
                    obj.remove("created");
                    obj.remove("permission");
                }
            }
        }
        format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&normalized).unwrap())
        )
    });

    let mut scenario_reports = Vec::new();
    let mut baseline_total_passed = 0usize;
    let mut baseline_total_samples = 0usize;
    let mut baseline_total_rejections = 0usize;
    let mut enabled_total_passed = 0usize;
    let mut enabled_total_samples = 0usize;
    let mut enabled_total_rejections = 0usize;

    for (index, spec) in SCENARIOS.iter().enumerate() {
        if only_scenario.is_some_and(|only| only != index) {
            continue;
        }
        let mut arms = BTreeMap::new();
        for variant in ["baseline", "enabled"] {
            if only_variant.as_deref().is_some_and(|v| v != variant) {
                continue;
            }
            let mut passed = 0usize;
            let mut committed = 0usize;
            let mut rejected_calls = 0usize;
            let mut rejection_breakdown: BTreeMap<String, usize> = BTreeMap::new();
            let mut failures = Vec::new();
            let mut sample_digests = Vec::new();

            for i in 0..samples {
                let sample = run_one_sample(index, variant, &url, &model).await;
                let ok = sample["passed"].as_bool().unwrap_or(false);
                if sample["committed"].as_bool().unwrap_or(false) {
                    committed += 1;
                }
                if let Some(d) = sample["prompt_digest"].as_str() {
                    sample_digests.push(d.to_owned());
                }
                if let Some(arr) = sample["wait_rejections"].as_array() {
                    rejected_calls += arr.len();
                    for kind in arr.iter().filter_map(Value::as_str) {
                        *rejection_breakdown.entry(kind.to_owned()).or_insert(0) += 1;
                    }
                }
                if ok {
                    passed += 1;
                } else {
                    failures.push(sample);
                }
                eprintln!(
                    "[semantic_wait_ab] scenario={} variant={} sample={}/{} ok={} (pass={}/{}, sw_rej={})",
                    spec.id,
                    variant,
                    i + 1,
                    samples,
                    ok,
                    passed,
                    i + 1,
                    rejected_calls,
                );
            }

            let rate = (passed as f64) / (samples as f64);
            if variant == "baseline" {
                baseline_total_passed += passed;
                baseline_total_samples += samples;
                baseline_total_rejections += rejected_calls;
            } else {
                enabled_total_passed += passed;
                enabled_total_samples += samples;
                enabled_total_rejections += rejected_calls;
            }
            arms.insert(
                variant.to_owned(),
                json!({
                    "variant": variant,
                    "samples": samples,
                    "committed": committed,
                    "passed": passed,
                    "rate": rate,
                    "semantic_wait_rejected_calls": rejected_calls,
                    "rejection_breakdown": rejection_breakdown,
                    "sample_digests": sample_digests,
                    "failures": failures,
                }),
            );
        }
        scenario_reports.push(json!({
            "id": spec.id,
            "title": spec.title,
            "arms": arms,
        }));
    }

    let evidence = json!({
        "schema_version": 1,
        "measured_at": chrono::Utc::now().to_rfc3339(),
        "source_commit": std::env::var("SHENKO_SOURCE_REVISION").unwrap_or_else(|_| "uncommitted".into()),
        "model": model,
        "model_card_sha256": model_card_sha256,
        "samples_per_variant": samples,
        "min_enabled_rate": min_rate,
        "concurrency": 1,
        "scenarios": scenario_reports,
        "totals": {
            "baseline": {
                "passed": baseline_total_passed,
                "samples": baseline_total_samples,
                "rate": if baseline_total_samples == 0 { 0.0 } else { (baseline_total_passed as f64) / (baseline_total_samples as f64) },
                "semantic_wait_rejected_calls": baseline_total_rejections,
            },
            "enabled": {
                "passed": enabled_total_passed,
                "samples": enabled_total_samples,
                "rate": if enabled_total_samples == 0 { 0.0 } else { (enabled_total_passed as f64) / (enabled_total_samples as f64) },
                "semantic_wait_rejected_calls": enabled_total_rejections,
            },
        },
    });

    if let Ok(path) = std::env::var("SHENKO_SEMANTIC_WAIT_EVIDENCE") {
        std::fs::write(&path, serde_json::to_string_pretty(&evidence).unwrap()).unwrap();
    }

    for scenario in evidence["scenarios"].as_array().unwrap() {
        if let Some(enabled) = scenario["arms"].get("enabled") {
            let rate = enabled["rate"].as_f64().unwrap_or(0.0);
            assert!(
                rate >= min_rate,
                "enabled arm below threshold {} on {}: {:.3} ({}/{})",
                min_rate,
                scenario["id"],
                rate,
                enabled["passed"],
                enabled["samples"],
            );
        }
    }
}
