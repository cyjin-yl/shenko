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

fn structured(text: &str, lines: &[&str]) -> Option<String> {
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
            let records: Vec<_> = lines
                .iter()
                .copied()
                .filter(|s| !s.trim().is_empty())
                .collect();
            if records.len() < 2 {
                return None;
            }
            for line in records.iter().take(16).chain(records.iter().rev().take(16)) {
                if !serde_json::from_str::<Value>(line).ok()?.is_object() {
                    return None;
                }
            }
            Some(format!(
                "NDJSON ({} records) keys: {}\nFirst: {}\nLast: {}",
                records.len(),
                keys(&serde_json::from_str(records.first()?).ok()?)?,
                prefix(records.first()?, 700),
                prefix(records.last()?, 700)
            ))
        }
    }
}

fn excerpt(lines: &[&str]) -> String {
    static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
        crate::plan::pattern(
            r"(?i)error\b|exception\b|\b(?:fail(?:ed)?|fatal|panic|traceback|TS\d+|HTTP [45]\d\d)",
        )
    });
    let head = lines[..lines.len().min(30)].join("\n");
    let tail = lines[lines.len().saturating_sub(35)..].join("\n");
    let mut body = prefix(&head, 1500).to_owned();
    for (i, line) in lines.iter().enumerate() {
        if let Some(found) = DIAGNOSTIC.find(line) {
            let (left, right) = line.split_at(found.start());
            body.push_str(&format!(
                "\n[first error @ line {}] {}{}",
                i + 1,
                suffix(left, 150),
                prefix(right, 450)
            ));
            break;
        }
    }
    if lines.len() > 65 {
        body.push_str(&format!(
            "\n[omitted lines 31–{}, edges may be clipped]",
            lines.len() - 35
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
    let error = input.is_error || code.or(reported).is_some_and(|c| c != 0);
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
    let lines: Vec<_> = input.output_text.split('\n').collect();
    let body = if error {
        None
    } else {
        structured(input.output_text, &lines)
    }
    .unwrap_or_else(|| excerpt(&lines));
    let last = input
        .output_text
        .trim_end()
        .lines()
        .next_back()
        .unwrap_or_default();
    let marker = if let Some(exit) = code {
        format!("[exit code: {exit}]")
    } else if reported.is_some()
        || last.starts_with("[exit code:")
        || last.starts_with("[Command finished with exit code ")
        || last.starts_with("[still running after ")
        || last.starts_with("[error:")
        || last == "[error]"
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
    let mut seen = std::collections::HashSet::new();
    for line in lines.iter().map(|line| line.trim()) {
        if line != marker && crate::plan::receipt_status(line) && seen.insert(line) {
            remaining = remaining.checked_sub(line.chars().count() + 1)?;
            if !body.lines().any(|sample| sample.trim() == line) {
                body.push('\n');
                body.push_str(line);
            }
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
            lines.len()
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
