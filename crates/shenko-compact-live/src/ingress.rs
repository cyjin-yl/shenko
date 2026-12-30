// SPDX-License-Identifier: Apache-2.0
// 由 dsh-live-compact 06db77a5 penro-ingress.js 移植，改用宿主提供的归档地址。
// Penro Loop (Xiangjin Xie)，见 NOTICE。
use crate::{
    LiveCompactConfig,
    ingress_econ::{PREVIEW, meets_floor},
};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

// DSH 名称及 Shenko 的原生任务名。历史回读不可递归归档，编辑器只有 view 属于纯读。
const EXCLUDED: &[&str] = &[
    "live_compact_context",
    "history.query",
    "history.inspect",
    "context_read",
    "edit",
    "write",
    "write_file",
    "edit_file",
    "todo_write",
    "subagent_run",
    "job_kill",
    "job_list",
    "workspace.create",
    "workspace.edit.replace",
    "workspace.edit.hashline",
];
const READS: &[&str] = &[
    "read",
    "read_file",
    "view",
    "fs_read",
    "workspace.read",
    "media.read",
    "str_replace_editor",
];
const SEARCHES: &[&str] = &["grep", "glob", "fs_search", "ls", "workspace.search"];
const SHELL: &[&str] = &["bash", "task_bash", "pwsh", "shell"];

/// 原生工具只能按账本中的委托种类分类。未绑定的 provider 别名不参与估价。
pub(crate) fn eligible_tool(item: &shenko_context_policy::HistoryItem) -> Option<&str> {
    let shenko_context_policy::ItemKind::ToolCall { tool, .. } = &item.kind else {
        return None;
    };
    let kind = match &item.native_tool {
        Some(fact) => fact.task_kind.as_deref()?,
        None if tool.starts_with("task_") || tool.is_empty() => return None,
        None => tool.as_str(),
    };
    (!EXCLUDED.contains(&kind)).then_some(kind)
}

pub(crate) fn is_read(name: &str) -> bool {
    READS.contains(&name)
}

/// 宿主只提交未中止、未封存、允许归档的顶层纯文本结果。`shell_exit_code` 只接受
/// 已核实的前台退出码。`is_ptc_all_reads` 需要非空且所有子调用均为纯读。
pub struct IngressInput<'a> {
    pub tool_name: &'a str,
    pub arguments: Option<&'a Value>,
    pub output_text: &'a str,
    pub is_error: bool,
    pub shell_exit_code: Option<i32>,
    pub is_ptc_all_reads: bool,
    pub used_tokens: u32,
    pub window_limit_tokens: u32,
    pub archive_id: &'a str,
    pub config: &'a LiveCompactConfig,
    pub estimator: &'a dyn Fn(&str) -> u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressPreview {
    pub preview_text: String,
    pub original_tokens: u32,
    pub preview_tokens: u32,
    pub saved_tokens: u32,
}

fn prefix(s: &str, limit: usize) -> &str {
    s.char_indices().nth(limit).map_or(s, |(at, _)| &s[..at])
}

fn suffix(s: &str, limit: usize) -> &str {
    s.char_indices()
        .rev()
        .nth(limit)
        .map_or(s, |(at, c)| &s[at + c.len_utf8()..])
}

fn keys(value: &Value) -> Option<String> {
    let names = value
        .as_object()?
        .keys()
        .take(32)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    Some(prefix(&names, 500).to_owned())
}

/// 首尾采样的行数，以及逐行扫描的上限。超出上限后只保留首尾采样和精确行数，
/// 原文仍按归档地址回读；32 MiB 的换行正文也不会按行数分配内存。
const HEAD_LINES: usize = 30;
const TAIL_LINES: usize = 35;
const RECORD_SAMPLES: usize = 16;
const MAX_SCAN_LINES: usize = 1 << 16;
/// 2400 字符的状态预算最多容纳约 400 条不同的状态行，候选再多必然保留原文。
const MAX_STATUS_LINES: usize = 1024;

static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    crate::plan::pattern(
        r"(?i)error\b|exception\b|\b(?:fail(?:ed)?|fatal|panic|traceback|TS\d+|HTTP [45]\d\d)",
    )
});

/// 一次有界扫描的结果：精确行数、首尾采样，以及上限内的首个诊断行和状态行。
struct Sampled<'a> {
    lines: usize,
    /// 只有整篇正文都落在扫描上限内时才是精确的非空行数。
    records: Option<usize>,
    head: Vec<&'a str>,
    tail: Vec<&'a str>,
    record_head: Vec<&'a str>,
    record_tail: Vec<&'a str>,
    first_error: Option<(usize, usize, &'a str)>,
    status: Vec<&'a str>,
}

fn sample(text: &str) -> Sampled<'_> {
    let mut sampled = Sampled {
        lines: 1,
        records: None,
        head: Vec::with_capacity(HEAD_LINES),
        tail: Vec::with_capacity(TAIL_LINES),
        record_head: Vec::with_capacity(RECORD_SAMPLES),
        record_tail: Vec::with_capacity(RECORD_SAMPLES),
        first_error: None,
        status: Vec::new(),
    };
    let mut seen = std::collections::HashSet::new();
    let mut records = 0usize;
    let mut complete = true;
    for (index, line) in text.split('\n').enumerate() {
        if index >= MAX_SCAN_LINES {
            complete = false;
            break;
        }
        sampled.lines = index + 1;
        if index < HEAD_LINES {
            sampled.head.push(line);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        records += 1;
        if sampled.record_head.len() < RECORD_SAMPLES {
            sampled.record_head.push(line);
        }
        if sampled.first_error.is_none()
            && let Some(found) = DIAGNOSTIC.find(line)
        {
            sampled.first_error = Some((index + 1, found.start(), line));
        }
        if sampled.status.len() < MAX_STATUS_LINES
            && crate::plan::receipt_status(trimmed)
            && seen.insert(trimmed)
        {
            sampled.status.push(trimmed);
        }
    }
    // 超出上限后不再逐行处理：行数用一次字节匹配精确统计，内存与时间都不随行数增长。
    if !complete {
        sampled.lines = text.matches('\n').count() + 1;
    } else {
        sampled.records = Some(records);
    }
    // 首尾采样从末尾反向取，同样有界；空行不进入记录样本。
    for line in text.rsplit('\n').take(TAIL_LINES) {
        sampled.tail.push(line);
    }
    sampled.tail.reverse();
    for line in text
        .rsplit('\n')
        .take(MAX_SCAN_LINES)
        .filter(|line| !line.trim().is_empty())
        .take(RECORD_SAMPLES)
    {
        sampled.record_tail.push(line);
    }
    sampled.record_tail.reverse();
    sampled
}

fn structured(text: &str, sampled: &Sampled<'_>) -> Option<String> {
    let text = text.trim_start();
    if !text.starts_with(['[', '{']) {
        return None;
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(values)) => Some(format!(
            "JSON array ({})\nFirst: {}\nLast: {}",
            values.len(),
            prefix(&values.first()?.to_string(), 500),
            prefix(&values.last()?.to_string(), 500)
        )),
        Ok(value) => Some(format!(
            "JSON object keys: {}\nSample: {}",
            keys(&value)?,
            prefix(text, 1000)
        )),
        Err(_) => {
            // 非空行数不精确时不能声称 NDJSON 记录数，退回普通文本摘要。
            let records = sampled.records?;
            if records < 2 {
                return None;
            }
            for line in sampled.record_head.iter().chain(sampled.record_tail.iter()) {
                if !serde_json::from_str::<Value>(line).ok()?.is_object() {
                    return None;
                }
            }
            let first = sampled.record_head.first()?;
            let last = sampled.record_tail.last()?;
            Some(format!(
                "NDJSON ({records} records) keys: {}\nFirst: {}\nLast: {}",
                keys(&serde_json::from_str(first).ok()?)?,
                prefix(first, 700),
                prefix(last, 700)
            ))
        }
    }
}

fn excerpt(sampled: &Sampled<'_>) -> String {
    let head = sampled.head.join("\n");
    let tail = sampled.tail.join("\n");
    let mut body = prefix(&head, 1500).to_owned();
    if let Some((number, at, line)) = sampled.first_error {
        let (left, right) = line.split_at(at);
        body.push_str(&format!(
            "\n[first error @ line {number}] {}{}",
            suffix(left, 150),
            prefix(right, 450)
        ));
    }
    if sampled.lines > HEAD_LINES + TAIL_LINES {
        body.push_str(&format!(
            "\n[omitted lines {}–{}, edges may be clipped]",
            HEAD_LINES + 1,
            sampled.lines - TAIL_LINES
        ));
    } else {
        body.push_str("\n[middle omitted]");
    }
    format!("{body}\n{}", suffix(&tail, 1750))
}

/// 只提出替换候选。宿主必须先原子归档原文并确认 `archive_id` 可回读，才可采用
/// `preview_text`。无候选、归档失败或地址冲突均须保留原文及其原始错误状态。
pub fn preview(input: &IngressInput<'_>) -> Option<IngressPreview> {
    let name = input.tool_name;
    let id = input.archive_id;
    let econ = &input.config.ingress;
    if EXCLUDED.contains(&name)
        || !econ.valid()
        || id.is_empty()
        || id.len() > 300
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._:/".contains(&b))
        || (name == "str_replace_editor" && input.arguments?.get("command")? != "view")
    {
        return None;
    }
    let read = is_read(name) || input.is_ptc_all_reads;
    let shell = SHELL.contains(&name);
    let code = input.shell_exit_code.filter(|_| shell);
    let reported = shell
        .then(|| crate::plan::exit_code(input.output_text))
        .flatten();
    if code
        .zip(reported)
        .is_some_and(|(actual, printed)| actual != printed)
    {
        return None;
    }
    // 正文末尾的错误标记先识别，错误下限、摘要选择和结尾标记共用同一次判定。
    let last = input
        .output_text
        .trim_end()
        .lines()
        .next_back()
        .unwrap_or_default();
    let textual_error = last.starts_with("[error:") || last == "[error]";
    let error = input.is_error || code.or(reported).is_some_and(|c| c != 0) || textual_error;
    let base = if read {
        econ.read_hard_cap_tokens
    } else {
        econ.compute_bash_ingress_threshold(input.used_tokens)
    };
    let threshold = if error {
        base.max(shenko_penro_policy::priors::ERROR_INGRESS_FLOOR_TOKENS as u32)
    } else {
        base
    };
    let total = (input.estimator)(input.output_text);
    let pressure = !read
        && !error
        && (SEARCHES.contains(&name) || code == Some(0))
        && input.used_tokens.saturating_add(total) >= input.window_limit_tokens
        && input.used_tokens < input.window_limit_tokens
        && input.output_text.chars().nth(200_000).is_none();
    if total < threshold && (!pressure || total < 2 * PREVIEW) {
        return None;
    }
    let sampled = sample(input.output_text);
    let body = if error {
        None
    } else {
        structured(input.output_text, &sampled)
    }
    .unwrap_or_else(|| excerpt(&sampled));
    let marker = if let Some(exit) = code {
        format!("[exit code: {exit}]")
    } else if reported.is_some()
        || last.starts_with("[exit code:")
        || last.starts_with("[Command finished with exit code ")
        || last.starts_with("[still running after ")
        || textual_error
    {
        last.to_owned()
    } else if error {
        "[error]".to_owned()
    } else {
        String::new()
    };
    let body = body.trim_end();
    let body = body.strip_suffix(&marker).unwrap_or(body).trim_end();
    let mut body = body.to_owned();
    // 首尾采样和结构化摘要都可能遗漏中间状态。只补完整的原始行，超预算保留原文。
    let mut remaining = 2400usize;
    for line in &sampled.status {
        if *line == marker {
            continue;
        }
        remaining = remaining.checked_sub(line.chars().count() + 1)?;
        if !body.lines().any(|sample| sample.trim() == *line) {
            body.push('\n');
            body.push_str(line);
        }
    }
    let tail = if marker.is_empty() {
        marker
    } else if input.is_error && marker != "[error]" {
        format!("\n[error]\n{marker}")
    } else {
        format!("\n{marker}")
    };
    let body_tokens = (input.estimator)(&format!("{body}{tail}"));
    // history.query 只接受原始 seq 或 event_id，CAS 地址由宿主回读服务解析。
    let readback = match id.strip_prefix("seq:").unwrap_or(id).parse::<u64>() {
        Ok(seq) => format!("history.query op=read seq={seq}"),
        Err(_) => format!(
            "context_read target={id} (history.query requires the original event_id or seq)"
        ),
    };
    // 统计字段也消耗预算。若注入的估算器无法在有限次数内收敛则保留原文。
    let mut saved = total;
    for _ in 0..4 {
        let text = format!(
            "{body}\n[live-compact:preview {} lines / ~{total} tokens, saved {saved}. Verbatim archived at pointer {id} — {readback}.]{tail}",
            sampled.lines
        );
        let cost = (input.estimator)(&text);
        if cost >= total {
            return None;
        }
        if saved != total - cost {
            saved = total - cost;
            continue;
        }
        let priced = total >= threshold
            && (read
                || econ.should_offload_measured_ingress(
                    input.used_tokens,
                    total,
                    cost,
                    body_tokens,
                ));
        let relieved = pressure
            && meets_floor(total, cost, body_tokens)
            && input.used_tokens.saturating_add(cost) < input.window_limit_tokens;
        return (priced || relieved).then_some(IngressPreview {
            preview_text: text,
            original_tokens: total,
            preview_tokens: cost,
            saved_tokens: saved,
        });
    }
    None
}
