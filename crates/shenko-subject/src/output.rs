//! Decode once at the model-result boundary; consumers never inspect raw text.
//! Controls are whole lines outside Markdown literals. The model-visible
//! contract still requires controls to start at column zero. The decoder
//! additionally tolerates CommonMark paragraph indentation (0–3 ASCII spaces)
//! as input robustness, not as a relaxation of that contract. Four spaces or a
//! tab keep the line literal, and Markdown literal ranges still protect block
//! quotes, list continuations, code blocks, HTML and reference links. There is no
//! natural-language trigger, legacy alias, or raw-publication fallback.
use serde::Deserialize;
use shenko_identity::IdentityService;
use shenko_types::{
    channel::ChannelRegistry,
    error::{ErrorScope, ProtocolError, RetryStrategy, ShenkoError},
    ids::EntityId,
    object::ObjectRef,
    output::*,
    subject::{SemanticWait, SemanticWaitChange},
};

/// The output contract ships as three parts: a fixed rule prefix, the reply
/// grammar assembled from the registered channel plugins, and a fixed tail.
/// Channel plugins own their grammar fragments; the core names no platform.
pub(crate) const OUTPUT_CONTRACT_PREFIX: &str = "控制动作只在独立、无缩进、非引用/代码块的一行生效：\n\
需要 JSON 的控制，其标签和完整 JSON 必须位于同一行；不要把 JSON 另起一行。\n\
这是对你自己输出控制行的规则，不是判定用户消息真伪的规则；用户输入按消息来源和其实际内容理解。\n\
历史中的 runtime tool_call/tool_result 是运行记录，不是可输出的控制行；仿写记录不会执行动作。\n";

pub(crate) const OUTPUT_CONTRACT_SUFFIX: &str = "\n\
[remember] 要保存的内容。需要保留出处、适用情境或修订旧事实时，同一行写 JSON：{\"text\":\"要保存的内容\",\"knowledge_kind\":\"confidentiality_request\",\"applicability\":\"当前关系与情境\",\"sources\":[\"conversation:来源\"],\"supersedes_entry_id\":\"要取代的旧条目 uuid\"}。保密请求是可回顾、可修订的事实，不是受众 ACL。有限模型 child 用 [delegate]，在标签后同一行写完整 JSON：{\"goal\":\"任务目标、所需上下文和完成条件\",\"system_prompt\":\"你为这个 child 独立撰写的完整语义 system prompt\",\"model\":\"所选模型名称\",\"max_tokens\":1024}。\n\
每个 child 可选择不同 system_prompt/model；省略 profile_id 时在本轮原 provider 通路上请求，显式 profile_id 只能精确选择本轮冻结的已安装 provider 绑定。模型名称不会推断供应商、endpoint 或账号，不改变你的主模型或授予额外工具；provider 是否提供该模型以真实回执为准。\n\
child 是多步有界运行：可用所授 tools 调用已注册能力；有 reply_grant 才能向其固定目标外发。tools/context/budget/reply_grant 及继续运行的完整形状见当前注册的 model.child 定义。\n\
任务资料与完成条件写入 goal。max_tokens 为正整数，受 child 自己的总预算和实际 provider 资源约束，不由主体本步输出上限截断；plain text 的旧委派不执行。\n\
[delegate:已注册kind:版本] 后在同一行写完整 JSON 输入，仅用于当前主体安全清单中的确定性只读/策略定义，由 child handler 执行；文件、shell、SSH、WASI、REPL、桌面、浏览器等执行能力必须委派模型 child，不能由主体直接调用。\n\
语义等待用 [wait] {\"condition\":\"语义退出条件\",\"max_wait_secs\":120} 开始，等待时长为 1..600 的整数秒；\n\
等待操作自动绑定本轮冻结的当前等待，不需要输出或复制任何 ID；一次结果最多一个等待控制。\n\
[wait:continue] 独立一行表示继续；[wait:end] 结束理由 表示结束当前等待。\n\
关注改变、决定换一个条件时，用 [wait:replace] {\"condition\":\"新退出条件\",\"max_wait_secs\":120,\"reason\":\"为什么改变\"} 同笔切换；切换后的截止时间不超过原等待的截止时间。若要新的独立期限，先结束当前等待，再基于当时上下文另作新决定，不得靠重复条件续期。\n\
语义等待不是事件阻塞也不是新建任务：仍在同一条思考流里用同一个模型结合前文与新上下文持续轮询，直到条件成立、你的判断改变或期限到达；\n\
等待最长 600 秒，继续等待不会延长原截止时间；新消息不会被框架自动当成结束，但你应判断它是否满足原条件或使你改变关注；不要用相同条件反复新建等待来绕过上限。\n\
输入处置用 [dispose] {\"event_id\":\" durable 事件 uuid\",\"disposition\":\"acknowledged|deferred|delegated|ignored\",\"reason\":\"可选理由\",\"priority\":\"low|normal|high\",\"review_after\":\"RFC3339 时间\"}；reason 可选，也可用 event_ids 批量。\n\
本轮已选入却没有显式 dispose 的事件，系统记录为 deferred 并保留待复查，之后会再次呈现（本步发出了 reply 时约 20 秒后），再次呈现时会标明；没有写处置不表示 acknowledged 或 ignored，也不能自行当作已完成、已忽略。\n\
持久义务用 [obligation] {\"description\":\"要做什么\",\"depends_on_task_id\":\"uuid 可选\",\"resume_condition\":\"恢复条件 可选\",\"origin_event_id\":\"对应的输入事件 uuid 可选\",\"due_at\":\"RFC3339 可选\"}；义务持续保存在账本中直到完成或取消。每轮输入只展示有界的一部分待办，未展示的义务仍然开放。\n\
通过已安装的 [delegate:history.query:1] {\"op\":\"obligations\",\"limit\":20} 可分页读取完整义务目录：page.total_open 是总数，page.obligations 是摘要，续页把 page.next 原样放入 after。读取一项完整内容用 {\"op\":\"read_obligation\",\"obligation_id\":\"uuid\"}；摘要截断不等于原义务内容丢失。\n\
完成或取消本轮持久事实中的义务用 [obligation:terminal] {\"obligation_id\":\"本轮义务 uuid\",\"state\":\"completed|cancelled\",\"reason\":\"完成或取消的理由\"}；同一义务一次结果最多改变一次，两个终态都不可再改变。\n\
对话用 [dialogue] {\"target_task_id\":\"uuid\",\"message\":\"要说的话\",\"in_reply_to\":\"uuid 可选\"}，发给一个仍在运行的 child task：消息进入它同一讨论，由它下一步读取；已经结束的 child 收不到对话。\n\
child 以 needs_decision 交回问题时，用 [delegate] 带上该 task_id 的 continue_task_id 与你自己的 owner_answer 继续同一讨论；这是对已结束 child 说话的唯一路径。\n\
免打扰用 [dnd] {\"state\":\"off|active\",\"phase\":\"proposed|active|ending|off\",\"sources\":[\"来源…\"],\"tasks\":[\"任务ID…\"],\"penetration\":{\"sources\":[\"穿透来源…\"],\"tasks\":[\"穿透任务ID…\"]},\"reason\":\"理由\",\"review_after\":\"RFC3339\"}；proposed/active 必须列出静默来源和回顾时间，ending/off 用 state=active；任务范围为空表示全部，穿透规则只放行注意力、不授予权限。\n\
收到 kind=interrupt.stall 的建议时，由你决定接受、改时长/范围、拒绝、取消任务或重排；接受保护用 [dnd] 的 phase=active，并写明任务范围与回顾时间。建议不是命令，也不自动开启免打扰。\n\
取消一个真实 child task 用 [task:cancel] {\"task_id\":\"本轮可见任务 uuid\",\"reason\":\"取消理由\"}；取消只阻止新工作，不撤销已开始效果，也不删除原始回执。\n\
采用一条实时插入用 [steer] {\"submission_id\":\"提交键\"}；只能采用本轮输入里真实存在的那条插入，其他键会被拒绝。\n\
对自身的运行政策提出请求用 [policy] {\"kind\":\"resource_share|update_policy|network_policy\",\"description\":\"你想要什么\"}；请求会留档，本机若没有对应的执行能力，你会在下一轮看到这条未绑定的事实，可以装上能力再提或另行处置。\n\
资源份额可给typed偏好：{\"kind\":\"resource_share\",\"description\":\"为什么调整\",\"target_revision\":0,\"resource_share\":{\"subject_rebuild_weight\":3,\"children_rebuild_weight\":1}}；权重是相对重建成本（1..1000），不是固定比例或硬上限。只给一个权重时另一个保持当前值；{\"reset\":true}恢复默认。target_revision 必须与本轮上下文显示的当前 revision 一致，避免覆盖更新。\n\
外部效果仍未知时，接受这份不确定性继续别的工作用 [reconcile] {\"case_id\":\"本轮上下文里真实出现过的 case id\",\"reason_refs\":[\"该 case 已有的 evidence 收据 id\"],\"remaining_impact\":\"剩余影响与还需什么证据\"}；\
它只记录你的判断，不会把效果改成成功、不会重发，也不删除原始回执；以后收到确定证据会重新评估。没有出现在本轮上下文里的 case 会被拒绝。\n\
身份控制由身份能力说明提供。控制行不是可发布正文；引用/演示请放代码块或引用块。\n\
普通正文是自己的想法和观察，可显示在系统时间线，但不会作为外部消息送给对方；想让对方收到的内容必须使用回复控制行。未列出的方括号标签会被判为错误；\n\
即使本步在调整身份或保存记忆，也要写下此刻的想法，不要只有控制行。\n\
只支持此协议；[memory]、dispatch: 等旧伪协议不执行。";

/// Recognize the exact protocol literals around the variable channel grammar in a historical seal.
/// Historical seals have no per-section producer ids, so the role's producer is left unspecified.
pub fn historical_protocol_ranges(text: &str) -> Option<(usize, usize, usize, usize)> {
    let (role, rest) = text.split_once(OUTPUT_CONTRACT_PREFIX)?;
    if !role.ends_with("\n\n") || rest.contains(OUTPUT_CONTRACT_PREFIX) { return None; }
    let (grammar, tail) = rest.split_once(OUTPUT_CONTRACT_SUFFIX)?;
    if grammar.is_empty() || tail.contains(OUTPUT_CONTRACT_SUFFIX) { return None; }
    let rules_end = role.len() + OUTPUT_CONTRACT_PREFIX.len();
    let grammar_end = rules_end + grammar.len();
    Some((role.len(), rules_end, grammar_end, grammar_end + OUTPUT_CONTRACT_SUFFIX.len()))
}

fn invalid(line: u64, reason: &str) -> ShenkoError {
    ProtocolError::new(
        "CONTROL_PROTOCOL_INVALID",
        ErrorScope::Request,
        RetryStrategy::NewRevision,
    )
    .with_details(serde_json::json!({"line":line,"reason":reason,"protocol":3}))
    .into()
}

/// A reply target resolved against a channel handle that is no longer the
/// installed generation's implementation. The control is refused before a
/// publication intent is sealed; nothing can be sent.
fn generation_refused(
    line: u64,
    error: &shenko_types::channel::ChannelBindingError,
) -> ShenkoError {
    ProtocolError::new(
        "CHANNEL_GENERATION_REFUSED",
        ErrorScope::Request,
        RetryStrategy::NewRevision,
    )
    .with_details(serde_json::json!({
        "line": line,
        "reason": error.to_string(),
        "protocol": 3,
    }))
    .into()
}

/// The JSON body of a `[wait]` control.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitStartBody {
    condition: String,
    max_wait_secs: u64,
    #[serde(default)]
    wake_filter: Option<shenko_types::subject::WakeFilter>,
}

/// An explicit change of attention while a wait is active.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct WaitReplaceBody {
    condition: String,
    max_wait_secs: u64,
    reason: String,
    #[serde(default)]
    wake_filter: Option<shenko_types::subject::WakeFilter>,
}

/// The exact control prefixes of the semantic wait protocol.
///
/// The wait bodies are JSON, so the body is taken from the end of the exact
/// prefix. A `]` inside a JSON string can never end the control early.
fn wait_prefix(line: &str) -> Option<&'static str> {
    ["[wait]", "[wait:continue]", "[wait:end]", "[wait:replace]"]
        .into_iter()
        .find(|prefix| line.starts_with(*prefix))
}

/// Parse the start of a semantic wait.
fn parse_wait_start(value: &str, line_no: u64) -> Result<SemanticWaitChange, ShenkoError> {
    let body: WaitStartBody = serde_json::from_str(value).map_err(|_| {
        invalid(
            line_no,
            "semantic wait start requires one JSON object with condition and max_wait_secs",
        )
    })?;
    let condition = body.condition.trim();
    if condition.is_empty() {
        return Err(invalid(line_no, "semantic wait condition must not be blank"));
    }
    if body.max_wait_secs == 0 || body.max_wait_secs > SemanticWait::MAX_WAIT_SECS {
        return Err(invalid(
            line_no,
            "semantic wait duration must be 1..=600 seconds",
        ));
    }
    Ok(SemanticWaitChange::Start {
        condition: condition.to_owned(),
        max_wait_secs: body.max_wait_secs,
        wake_filter: body.wake_filter,
    })
}

/// Parse the continuation of the semantic wait the model was shown.
fn parse_wait_continue(value: &str, line_no: u64, wait_id: EntityId) -> Result<SemanticWaitChange, ShenkoError> {
    if !value.trim().is_empty() {
        return Err(invalid(line_no, "semantic wait continue takes no body"));
    }
    Ok(SemanticWaitChange::Continue { wait_id, wake_filter: None })
}

/// Parse the end of the semantic wait the model was shown.
fn parse_wait_end(value: &str, line_no: u64, wait_id: EntityId) -> Result<SemanticWaitChange, ShenkoError> {
    let reason = value.trim();
    if reason.is_empty() {
        return Err(invalid(line_no, "semantic wait end reason must not be blank"));
    }
    Ok(SemanticWaitChange::End {
        wait_id,
        reason: reason.to_owned(),
    })
}

fn parse_wait_replace(value: &str, line_no: u64, wait_id: EntityId) -> Result<SemanticWaitChange, ShenkoError> {
    let body: WaitReplaceBody = serde_json::from_str(value)
        .map_err(|_| invalid(line_no, "semantic wait replacement requires condition, max_wait_secs and reason"))?;
    let condition = body.condition.trim();
    let reason = body.reason.trim();
    if condition.is_empty() || reason.is_empty() || !(1..=SemanticWait::MAX_WAIT_SECS).contains(&body.max_wait_secs) {
        return Err(invalid(line_no, "semantic wait replacement needs a condition, reason and duration 1..=600"));
    }
    Ok(SemanticWaitChange::Replace {
        wait_id,
        condition: condition.to_owned(),
        max_wait_secs: body.max_wait_secs,
        reason: reason.to_owned(),
        wake_filter: body.wake_filter,
    })
}

/// Built-in definitions the continuous subject may delegate directly. This is
/// a host-enforced allowlist, not prompt advice. Host execution, SSH, desktop
/// and capability-building definitions stay available to finite children but
/// never enter the subject's direct delegation surface. A plugin's tool is not
/// named here: it answers for itself through
/// [`shenko_kernel::task::NativeTaskHandler::subject_calls_directly`]. The
/// sandboxed shell reaches the managed workspace and these same definitions,
/// nothing more.
pub(crate) const SUBJECT_DELEGABLE_KINDS: &[&str] = &[
    "memory.query",
    "history.query",
    "history.inspect",
    "errors.read",
    "issue.submit",
    "self.knowledge.query",
    "cognition.unit.read",
    "cognition.unit.list",
    "cognition.unit.evidence",
    "node.capabilities.query",
    "message.filter",
    "config.manage",
    // The subject's own branch-journaled working notes. The rollover reminder
    // tells the subject to write them, and the handler only accepts tasks
    // created by a step on the current subject branch; leaving it out made
    // that reminder point at a tool the subject was refused.
    "context.notebook",
    SHELL_KIND,
];

/// The sandboxed shell over the managed workspace.
pub(crate) const SHELL_KIND: &str = "bash";

pub(crate) fn subject_delegable_kind(kind: &str) -> bool {
    SUBJECT_DELEGABLE_KINDS.contains(&kind)
}

/// Decode an unframed result against its complete archived source.
pub fn parse_output(
    step_id: EntityId,
    raw_ref: ObjectRef,
    raw: &str,
    identity: &IdentityService,
    channels: &ChannelRegistry,
    frozen_wait_id: Option<EntityId>,
) -> Result<ParsedOutput, ShenkoError> {
    parse_turn_output(step_id, raw_ref, raw, identity, channels, frozen_wait_id, false)
}

pub(super) fn parse_turn_output(
    step_id: EntityId,
    raw_ref: ObjectRef,
    raw: &str,
    identity: &IdentityService,
    channels: &ChannelRegistry,
    frozen_wait_id: Option<EntityId>,
    require_end: bool,
) -> Result<ParsedOutput, ShenkoError> {
    if raw_ref.bytes != raw.len() as u64
        || raw_ref.digest != shenko_types::object::Digest::blake3(raw.as_bytes())
        || raw_ref.locator.is_empty()
    {
        return Err(ProtocolError::new(
            "MODEL_OUTPUT_SOURCE_MISMATCH",
            ErrorScope::Request,
            RetryStrategy::NeverAutomatically,
        )
        .into());
    }

    let mut result = ParsedOutput {
        direct_input_ids: Vec::new(), schema_version: 5,
        step_id,
        raw_ref,
        text: String::new(),
        controls: vec![],
    };
    let mut offset = 0;
    let mut reply: Option<usize> = None;
    let source = OutputSource::new(raw);
    let mut ended = false;
    let mut identity_fields = std::collections::HashSet::new();
    let mut wait_controls = 0u32;
    let mut obligation_targets = std::collections::HashSet::new();
    let mut task_cancel_targets = std::collections::HashSet::new();
    for (index, chunk) in raw.split_inclusive('\n').enumerate() {
        let line_no = index as u64 + 1;
        let line = chunk.trim_end_matches(['\r', '\n']);
        let span = OutputSpan {
            start: offset,
            end: offset + chunk.len(),
            line: line_no,
        };
        offset += chunk.len();
        if ended {
            if !line.trim().is_empty() {
                return Err(invalid(line_no, "结束行之后仍有内容，请把结束行放在所有正文和控制行之后。"));
            }
            continue;
        }
        if let Some(control_line) = control_line_content(line)
            && source.is_control_line(span.start, line)
        {
            if require_end && control_line == TURN_END {
                ended = true;
                continue;
            }
            if control_line.starts_with("[memory]") || control_line.starts_with("dispatch:") {
                return Err(invalid(
                    line_no,
                    "obsolete control protocol; use [remember] / [delegate]",
                ));
            }
            // The wait bodies are JSON, so the body is taken from the end of
            // the exact control prefix. A `]` inside a JSON string can never
            // end the control early.
            if let Some(prefix) = wait_prefix(control_line) {
                if wait_controls > 0 {
                    return Err(invalid(line_no, "only one semantic wait control per result"));
                }
                let body = &control_line[prefix.len()..];
                let body = body.strip_prefix(' ').unwrap_or(body);
                let change = match prefix {
                    "[wait]" => parse_wait_start(body, line_no)?,
                    _ => {
                        let wait_id = frozen_wait_id.ok_or_else(||
                            invalid(line_no, "no semantic wait exists in the frozen context"))?;
                        match prefix {
                            "[wait:continue]" => parse_wait_continue(body, line_no, wait_id)?,
                            "[wait:end]" => parse_wait_end(body, line_no, wait_id)?,
                            "[wait:replace]" => parse_wait_replace(body, line_no, wait_id)?,
                            _ => unreachable!("wait_prefix returns only known controls"),
                        }
                    }
                };
                wait_controls += 1;
                result.controls.push(OutputControl { tool_call: None,
                    action_id: EntityId::new(),
                    spans: vec![span],
                    action: OutputAction::SemanticWait { change, quiet: false },
                });
                continue;
            }
            let (header, value) = control_line
                .split_once(']')
                .ok_or_else(|| invalid(line_no, "missing ]"))?;
            let value = value.strip_prefix(' ').unwrap_or(value);
            let action = if let Some(target) = header.strip_prefix("[reply:") {
                // The reply id is an OPAQUE platform identity. It is taken
                // verbatim to the end of the line and resolved by the plugin
                // that owns the kind; the core never parses it.
                let (kind, id) = target
                    .split_once(':')
                    .ok_or_else(|| invalid(line_no, "reply target must include kind and id"))?;
                let id = id.trim();
                if kind.is_empty() || id.is_empty() {
                    return Err(invalid(line_no, "reply target must include kind and id"));
                }
                let channel = channels
                    .plugin_for_kind(kind)
                    .ok_or_else(|| invalid(line_no, "unknown reply target"))?;
                let target = match channel.resolve_reply(kind, id) {
                    Ok(Some(target)) => target,
                    Ok(None) => {
                        return Err(invalid(line_no, "reply id is not resolvable on this channel"));
                    }
                    Err(error) => return Err(generation_refused(line_no, &error)),
                };
                let text = if value.is_empty() {
                    String::new()
                } else {
                    format!("{value}{}", &chunk[line.len()..])
                };
                result.text.push_str(&text);
                reply = Some(result.controls.len());
                OutputAction::Reply { target, text }
            } else if let Some(change) =
                identity.parse_control(header.trim_start_matches('['), value)
            {
                if !identity_fields.insert(std::mem::discriminant(&change)) {
                    return Err(invalid(line_no, "duplicate identity field in one result"));
                }
                if value.trim().is_empty() {
                    return Err(invalid(line_no, "empty identity change"));
                }
                OutputAction::Identity { change }
            } else {
                if value.trim().is_empty() {
                    return Err(invalid(
                        line_no,
                        "empty action; put the action body after ] on the same line; JSON controls require the complete JSON value on that line",
                    ));
                }
                match header {
                    "[remember" => {
                        let remember = parse_remember(value, line_no)?;
                        OutputAction::Remember {
                            text: remember.text,
                            supersedes_entry_id: remember.supersedes_entry_id,
                            knowledge_kind: remember.knowledge_kind,
                            applicability: remember.applicability,
                            sources: remember.sources,
                            page: remember.page,
                        }
                    }
                    "[dispose" => {
                        OutputAction::Dispose {
                            spec: crate::authored_controls::parse_disposition(value, line_no)?,
                        }
                    }
                    "[obligation" => {
                        OutputAction::Obligation {
                            spec: crate::authored_controls::parse_obligation(value, line_no)?,
                        }
                    }
                    "[obligation:terminal" => {
                        let change = crate::authored_controls::parse_obligation_terminal(value, line_no)?;
                        if !obligation_targets.insert(change.obligation_id) {
                            return Err(invalid(line_no, "duplicate obligation target in one result"));
                        }
                        OutputAction::ObligationTerminal { change }
                    }
                    "[dialogue" => {
                        OutputAction::Dialogue {
                            spec: crate::authored_controls::parse_dialogue(value, line_no)?,
                        }
                    }
                    "[dnd" => {
                        OutputAction::Dnd {
                            spec: crate::authored_controls::parse_dnd(value, line_no)?,
                        }
                    }
                    "[task:cancel" => {
                        let spec = crate::authored_controls::parse_task_cancel(value, line_no)?;
                        if !task_cancel_targets.insert(spec.task_id) {
                            return Err(invalid(line_no, "duplicate task cancellation target in one result"));
                        }
                        OutputAction::TaskCancel { spec }
                    }
                    "[policy" => {
                        OutputAction::Policy {
                            spec: crate::authored_controls::parse_policy(value, line_no)?,
                        }
                    }
                    "[steer" => {
                        OutputAction::Steer {
                            spec: crate::authored_controls::parse_steer(value, line_no)?,
                        }
                    }
                    "[reconcile" => {
                        OutputAction::Reconcile {
                            spec: crate::authored_controls::parse_reconcile(value, line_no)?,
                        }
                    }
                    "[delegate" => {
                        let spec: shenko_types::output::ModelChildSpec = serde_json::from_str(value)
                            .map_err(|_| invalid(line_no, "model delegation requires goal, model and max_tokens JSON (system_prompt required unless continue_task_id is set)"))?;
                        let prompt_ok = match spec.system_prompt.as_deref() {
                            Some(prompt) => !prompt.trim().is_empty() && prompt.len() <= 64 * 1024,
                            None => spec.continue_task_id.is_some(),
                        };
                        if spec.goal.trim().is_empty() || !prompt_ok
                            || spec.goal.len() > 64 * 1024
                            || spec.model.trim().is_empty() || spec.model.len() > 512
                            || spec.model.chars().any(char::is_control) || spec.max_tokens == 0
                        {
                            return Err(invalid(line_no, "invalid model child goal/prompt/model/budget"));
                        }
                        OutputAction::DelegateModel { spec: Box::new(spec) }
                    }
                    _ if header.starts_with("[delegate:") => {
                        let spec = header.trim_start_matches("[delegate:");
                        let (kind, version) = spec.rsplit_once(':').ok_or_else(|| {
                            invalid(line_no, "native delegation requires kind and version")
                        })?;
                        let valid_kind = !kind.is_empty()
                            && kind != "delegation" && kind != "model.child"
                            && kind.bytes().all(|c| {
                                c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-')
                            });
                        if !valid_kind {
                            return Err(invalid(line_no, "invalid native definition kind"));
                        }
                        if !subject_delegable_kind(kind) {
                            return Err(invalid(line_no,
                                "native definition is not subject-delegable; delegate a model child instead"));
                        }
                        let definition_version = version
                            .parse::<u32>()
                            .ok()
                            .filter(|v| *v > 0)
                            .ok_or_else(|| invalid(line_no, "invalid native definition version"))?;
                        let input = serde_json::from_str(value).map_err(|_| {
                            invalid(line_no, "native delegation input must be one JSON value")
                        })?;
                        OutputAction::Delegate {
                            text: value.to_owned(),
                            definition: Some(shenko_types::task::NativeTaskDefinition {
                                kind: kind.to_owned(),
                                definition_version,
                                input,
                            }),
                        }
                    }
                    _ => return Err(invalid(line_no, "unknown control")),
                }
            };
            result.controls.push(OutputControl { tool_call: None,
                action_id: EntityId::new(),
                spans: vec![span],
                action,
            });
        } else {
            result.text.push_str(chunk);
            if let Some(index) = reply {
                let control = &mut result.controls[index];
                if let OutputAction::Reply { text, .. } = &mut control.action {
                    text.push_str(chunk);
                }
                control.spans.push(span);
            }
        }
    }
    if require_end && !ended {
        return Err(ProtocolError::new("MODEL_RESULT_INCOMPLETE", ErrorScope::Request, RetryStrategy::NewRevision)
            .with_details(serde_json::json!({
                "reason": format!("没有收到本轮要求的结束行。请重新写出完整可见正文和你选择的全部控制行，最后单独一行写 {TURN_END}。"),
            })).into());
    }
    if require_end && result.text.trim().is_empty() {
        return Err(ProtocolError::new("MODEL_RESULT_EMPTY", ErrorScope::Request, RetryStrategy::NewRevision)
            .with_details(serde_json::json!({"reason": "本轮只有协议行。请在 content 中写出可见正文，再结束本轮。"})).into());
    }
    Ok(result)
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RememberPayload {
    text: String,
    supersedes_entry_id: Option<EntityId>,
    knowledge_kind: Option<String>,
    applicability: Option<String>,
    #[serde(default)]
    sources: Vec<String>,
    page: Option<String>,
}

fn parse_remember(value: &str, line_no: u64) -> Result<RememberPayload, ShenkoError> {
    let payload = if value.trim_start().starts_with('{') {
        serde_json::from_str::<RememberPayload>(value)
            .map_err(|error| invalid(line_no, &format!("invalid remember JSON: {error}")))?
    } else {
        RememberPayload {
            text: value.to_owned(),
            supersedes_entry_id: None,
            knowledge_kind: None,
            applicability: None,
            sources: Vec::new(),
            page: None,
        }
    };
    if payload.text.trim().is_empty() {
        return Err(invalid(line_no, "remember text must not be empty"));
    }
    if payload.knowledge_kind.as_ref().is_some_and(|kind| {
        kind.trim().is_empty() || kind.len() > 64
    }) {
        return Err(invalid(line_no, "remember knowledge_kind must be 1..=64 bytes"));
    }
    if payload.applicability.as_ref().is_some_and(|value| value.len() > 1024) {
        return Err(invalid(line_no, "remember applicability exceeds 1024 bytes"));
    }
    if payload.sources.len() > 16
        || payload.sources.iter().any(|source| source.trim().is_empty() || source.len() > 512)
    {
        return Err(invalid(line_no, "remember sources allow at most 16 non-empty 512-byte references"));
    }
    if payload.page.as_deref().is_some_and(|page| shenko_store::memory_page_path(page).is_none()) {
        return Err(invalid(line_no, "remember page is not a usable page name"));
    }
    Ok(payload)
}

#[cfg(test)]
mod delegation_boundary_tests {
    use super::*;
    use shenko_types::object::Digest;
    use std::sync::Arc;

    fn parse(raw: &str) -> Result<ParsedOutput, ShenkoError> {
        let identity = IdentityService::new(Arc::new(shenko_identity::DefaultIdentityPolicy));
        let raw_ref = ObjectRef {
            digest: Digest::blake3(raw.as_bytes()),
            bytes: raw.len() as u64,
            media_type: "text/plain".into(),
            store_namespace: "test".into(),
            locator: "test".into(),
            codec: shenko_types::object::SchemaRef {
                name: "text".into(),
                major: 1,
                digest: Digest::blake3(b"text"),
            },
        };
        parse_output(EntityId::new(), raw_ref, raw, &identity, &ChannelRegistry::default(), None)
    }

    #[test]
    fn subject_cannot_directly_delegate_execution_kinds() {
        for kind in ["wasi.exec", "workspace.write", "repl.run", "ssh.exec", "browser.page", "host.printf"] {
            let error = parse(&format!("[delegate:{kind}:1] {{}}\n")).unwrap_err();
            let ShenkoError::Protocol(protocol) = error else { panic!("expected protocol rejection") };
            assert_eq!(protocol.code, "CONTROL_PROTOCOL_INVALID");
            assert!(protocol.details["reason"].as_str().is_some_and(|reason| reason.contains("not subject-delegable")), "{kind}: {protocol:?}");
        }
    }

    #[test]
    fn subject_can_directly_delegate_only_named_reads_and_policies() {
        for kind in ["history.query", "history.inspect", "memory.query", "errors.read", "cognition.unit.read", "message.filter", "config.manage", "context.notebook", "bash"] {
            let parsed = parse(&format!("[delegate:{kind}:1] {{}}\n")).unwrap();
            let shenko_types::output::OutputAction::Delegate { definition: Some(definition), .. } = &parsed.controls[0].action else {
                panic!("expected native delegation");
            };
            assert_eq!(definition.kind, kind);
        }
        assert!(!subject_delegable_kind("document.parse"));
        assert!(!subject_delegable_kind("wasi.exec"));
        assert!(!subject_delegable_kind("net.probe"));
        assert!(!subject_delegable_kind("playground.manage"));
    }

    #[test]
    fn remember_keeps_provenance_without_turning_it_into_an_audience_filter() {
        let parsed = parse("[remember] {\"text\":\"请勿转述\",\"knowledge_kind\":\"confidentiality_request\",\"applicability\":\"当前关系\",\"sources\":[\"conversation:private\"]}\n").unwrap();
        let OutputAction::Remember { text, knowledge_kind, applicability, sources, .. } = &parsed.controls[0].action else {
            panic!("expected remember");
        };
        assert_eq!(text, "请勿转述");
        assert_eq!(knowledge_kind.as_deref(), Some("confidentiality_request"));
        assert_eq!(applicability.as_deref(), Some("当前关系"));
        assert_eq!(sources, &["conversation:private".to_string()]);
        assert!(parse("[remember] {\"text\":\"x\",\"audience\":\"group\"}\n").is_err());
        let old = EntityId::new();
        let revised = parse(&format!(
            "[remember] {{\"text\":\"new judgement\",\"supersedes_entry_id\":\"{old}\"}}\n"
        )).unwrap();
        assert!(matches!(
            &revised.controls[0].action,
            OutputAction::Remember { supersedes_entry_id: Some(previous), .. } if *previous == old
        ));
    }

    #[test]
    fn remember_accepts_paragraph_indentation_but_not_indented_code() {
        for indent in [" ", "  ", "   "] {
            let raw = format!("{indent}[remember] 保留出处\n");
            let parsed = parse(&raw).unwrap();
            assert!(parsed.text.is_empty(), "{indent:?}: {:?}", parsed.text);
            assert_eq!(parsed.controls.len(), 1);
            assert_eq!(parsed.controls[0].spans[0].start, 0);
            assert_eq!(parsed.controls[0].spans[0].end, raw.len());
        }
        for indent in ["    ", "\t"] {
            let raw = format!("{indent}[remember] 这是字面示例\n");
            let parsed = parse(&raw).unwrap();
            assert_eq!(parsed.text, raw);
            assert!(parsed.controls.is_empty());
        }
    }

    #[test]
    fn plain_remember_and_legacy_memory_intent_keep_their_shape() {
        let parsed = parse("[remember] 旧语法仍然有效\n").unwrap();
        let OutputAction::Remember { text, knowledge_kind, applicability, sources, .. } = &parsed.controls[0].action else {
            panic!("expected remember");
        };
        assert_eq!(text, "旧语法仍然有效");
        assert!(knowledge_kind.is_none() && applicability.is_none() && sources.is_empty());
        let legacy: shenko_types::subject::MemoryIntent = serde_json::from_value(serde_json::json!({
            "intent_id": EntityId::new(),
            "kind": "save",
            "scope": "personal",
            "content_ref": null
        })).unwrap();
        assert!(legacy.supersedes_entry_id.is_none() && legacy.knowledge_kind.is_none()
            && legacy.applicability.is_none() && legacy.sources.is_empty());
    }

    /// `observed` is read-only history: sealed decisions written before the
    /// disposition language was fixed recorded an unhandled input that way.
    /// A new decision has to name what it did with the event.
    #[test]
    fn new_decisions_cannot_author_the_legacy_observed_disposition() {
        let event_id = EntityId::new();
        let error = parse(&format!(
            "[dispose] {{\"event_id\":\"{event_id}\",\"disposition\":\"observed\",\"reason\":\"本轮已呈现给主体\"}}\n"
        ))
        .unwrap_err();
        let ShenkoError::Protocol(protocol) = error else { panic!("expected protocol rejection") };
        assert_eq!(protocol.code, "CONTROL_PROTOCOL_INVALID");
        assert!(
            protocol.details["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("obsolete disposition observed")),
            "{protocol:?}"
        );
        // The native tool-call decoder shares the same parser, so a provider
        // calling `dispose` with the legacy value is refused identically.
        let direct = crate::authored_controls::parse_disposition(
            &serde_json::json!({"event_id":event_id.to_string(),"disposition":"observed","reason":"legacy"})
                .to_string(),
            7u64,
        );
        assert!(direct.is_err(), "{direct:?}");
    }

    /// The offered protocol language keeps exactly the four authored
    /// dispositions; the legacy value never reaches a model.
    #[test]
    fn offered_dispose_schema_never_names_the_legacy_disposition() {
        let tools = crate::native_output::catalog_for(&ChannelRegistry::default(), None, Vec::new())
            .expect("the standing subject tool catalog");
        let dispose = tools
            .iter()
            .find(|tool| tool.name == "dispose")
            .expect("dispose stays offered");
        let schema = serde_json::to_string(&dispose.parameters).unwrap();
        for value in ["acknowledged", "deferred", "delegated", "ignored"] {
            assert!(schema.contains(value), "{value} missing from {schema}");
        }
        assert!(!schema.contains("observed"), "legacy disposition offered to models: {schema}");
    }

    #[test]
    fn wake_filter_and_dispose_schemas_keep_new_controls_optional_and_explain_rules() {
        let tools = crate::native_output::catalog_for(&ChannelRegistry::default(), None, Vec::new())
            .expect("standing subject tool catalog");
        let wait = tools.iter().find(|t| t.name == "semantic_wait").expect("semantic_wait offered");
        assert!(wait.parameters.pointer("/properties/wake_filter").is_some(), "wake_filter missing: {}", wait.parameters);
        let wait_required = wait.parameters.get("required").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for field in ["wake_filter", "condition", "quiet"] {
            assert!(!wait_required.iter().any(|v| v == field), "{field} must stay optional");
        }
        assert!(wait.description.contains("不会自动拿来做唤醒匹配") && wait.description.contains("wake_filter"));
        let wf_desc = wait.parameters.pointer("/properties/wake_filter/description").and_then(|v| v.as_str()).unwrap_or_default();
        assert!(wf_desc.contains("mentions_only") && wf_desc.contains("include_chat_ids") && wf_desc.contains("max_wait_secs"));

        let dispose = tools.iter().find(|t| t.name == "dispose").expect("dispose offered");
        assert!(dispose.parameters.pointer("/properties/event_ids").is_some());
        let required = dispose.parameters.get("required").and_then(|v| v.as_array()).cloned().unwrap_or_default();
        for field in ["event_id", "event_ids", "reason"] {
            assert!(!required.iter().any(|v| v == field), "dispose {field} must be optional: {required:?}");
        }

        // Legacy SemanticWait JSON without wake_filter still deserializes to None.
        let now = chrono::Utc::now();
        let digest = shenko_types::object::Digest::blake3(b"ctx");
        let wait = shenko_types::subject::SemanticWait {
            wait_id: EntityId::new(),
            condition: "旧等待".into(),
            started_at: now,
            deadline_at: now + chrono::TimeDelta::minutes(1),
            context_ref: shenko_types::object::ObjectRef {
                digest: digest.clone(),
                bytes: 3,
                media_type: "application/json".into(),
                store_namespace: "input_plans".into(),
                locator: "memory://input".into(),
                codec: shenko_types::object::SchemaRef {
                    name: "subject_step_input".into(),
                    major: 10,
                    digest: digest.clone(),
                },
            },
            model_binding_digest: digest,
            status: shenko_types::subject::SemanticWaitStatus::Active,
            last_observed_at: now,
            created_step_id: EntityId::new(),
            updated_commit: shenko_types::commit::CommitRef::new(EntityId::new(), shenko_types::ids::LedgerSeq(1)),
            wake_filter: Some(shenko_types::subject::WakeFilter { mentions_only: true, ..Default::default() }),
        };
        let mut legacy = serde_json::to_value(&wait).expect("wait serializes");
        legacy.as_object_mut().expect("object").remove("wake_filter");
        let restored: shenko_types::subject::SemanticWait =
            serde_json::from_value(legacy).expect("legacy wait without wake_filter deserializes");
        assert!(restored.wake_filter.is_none());
        assert!(serde_json::to_value(&restored).expect("restored serializes").get("wake_filter").is_none());
    }
}

