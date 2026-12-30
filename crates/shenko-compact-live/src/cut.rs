// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Merkyor
// 移植自 dsh-live-compact 06db77a5 plan.js。用账本 call_id 闭合区间，保留 Shenko 原文屏障。
use crate::{
    LiveCompactConfig,
    ingress::{eligible_tool, is_read},
};
use shenko_context_policy::{CallStatus, HistoryItem, ItemKind};
use std::{collections::HashMap, ops::Range};

pub(crate) struct Cut {
    pub range: Range<usize>,
    pub gain: u32,
    pub pointer: bool,
}

#[derive(Default)]
struct Pair {
    first: usize,
    last: usize,
    read: bool,
    excluded: bool,
    complete: bool,
    invalid: bool,
}

struct Round {
    range: Range<usize>,
    finished: bool,
    protected: bool,
    pointer: bool,
    tokens: u32,
    gain: u32,
}

// 检查点只由宿主写入的事件推进保护边界。工具正文、用户消息和模型输出都能
// 携带这些前缀，按正文判定会让任意内容伪造边界；账本记录的事件种类才是可信元数据。
fn is_checkpoint(item: &HistoryItem) -> bool {
    let host_authored = match &item.kind {
        ItemKind::System => true,
        ItemKind::Other { role, .. } => role == "system",
        _ => false,
    };
    host_authored
        && (item.text.starts_with("[较早对话的摘录]")
            || item.text.starts_with("Spine extract.")
            || item.text.starts_with("[live-compact:pointer")
            || item.text.starts_with("[history seq "))
}

// units() 会解开跨 Pending 的外层已结算调用。这里在选切点之前先补齐更严格的
// balancedBefore/After 边界。每个调用只存两个位置，交错区间用最远右端点合并。
fn rounds(items: &[HistoryItem], cfg: &LiveCompactConfig) -> Vec<Round> {
    let mut pairs: HashMap<&str, Pair> = HashMap::new();
    let mut last_user = None;
    let mut floor = 0;
    for (i, item) in items.iter().enumerate() {
        if is_checkpoint(item) {
            floor = i;
        }
        match &item.kind {
            ItemKind::User => last_user = Some(i),
            ItemKind::ToolCall {
                call_id, status, ..
            } => {
                let kind = eligible_tool(item);
                pairs
                    .entry(call_id)
                    .and_modify(|p| {
                        p.invalid = true;
                        p.last = i;
                    })
                    .or_insert(Pair {
                        first: i,
                        last: i,
                        read: kind.is_some_and(is_read),
                        excluded: kind.is_none(),
                        invalid: call_id.is_empty() || status.requires_verbatim(),
                        ..Pair::default()
                    });
            }
            ItemKind::ToolResult { call_id, status } => {
                let pair = pairs.entry(call_id).or_insert_with(|| Pair {
                    first: i,
                    invalid: true,
                    ..Pair::default()
                });
                pair.invalid |= pair.complete || status.requires_verbatim();
                pair.complete = true;
                pair.last = i;
            }
            _ => {}
        }
    }
    let mut rounds = Vec::new();
    let mut start = 0;
    let mut end = 0;
    let mut tokens = 0u32;
    let mut gain = 0u32;
    let mut protected = false;
    let mut finished = false;
    let mut pointer = false;
    for (i, item) in items.iter().enumerate() {
        tokens = tokens.saturating_add(item.tokens);
        if !matches!(item.kind, ItemKind::System | ItemKind::User) {
            gain = gain.saturating_add(item.tokens);
        }
        protected |=
            !item.readable_in_full || i <= floor || Some(i) == last_user || !item.images.is_empty();
        match &item.kind {
            // 独立思考字段不得被摘录到普通模型可见文本中。
            ItemKind::System
            | ItemKind::Other { .. }
            | ItemKind::AssistantReasoning
            | ItemKind::Assistant { cancelled: true } => protected = true,
            ItemKind::ToolCall { call_id, .. } | ItemKind::ToolResult { call_id, .. } => {
                let pair = &pairs[call_id.as_str()];
                end = end.max(pair.last);
                protected |=
                    pair.excluded || pair.invalid || !pair.complete || pair.first >= pair.last;
                if let ItemKind::ToolResult { status, .. } = item.kind {
                    finished |= !pair.invalid && status.is_resolved();
                    if item.tokens >= cfg.chunk_max
                        || (pair.read && item.tokens >= cfg.ingress.read_hard_cap_tokens)
                    {
                        pointer = true;
                    } else if pair.read && item.tokens >= cfg.chunk_min {
                        protected = true;
                    }
                }
            }
            _ => {}
        }
        if i >= end {
            // 指针只能代替一次完整、成功的工具往返，不能吞掉夹在中间的正文或失败证据。
            if pointer {
                protected |= i != start + 1
                    || !matches!(
                        items[start].kind,
                        ItemKind::ToolCall {
                            status: CallStatus::Executed { ok: true },
                            ..
                        }
                    )
                    || !matches!(
                        item.kind,
                        ItemKind::ToolResult {
                            status: CallStatus::Executed { ok: true },
                            ..
                        }
                    );
            }
            rounds.push(Round {
                range: start..i + 1,
                finished,
                protected,
                pointer,
                tokens,
                gain,
            });
            start = i + 1;
            (tokens, gain, protected, finished, pointer) = (0, 0, false, false, false);
        }
    }
    rounds
}

pub(crate) fn select(items: &[HistoryItem], cfg: &LiveCompactConfig) -> Option<Cut> {
    let rounds = rounds(items, cfg);
    let mut keep = cfg.keep_rounds;
    let mut gain = 0u32;
    let mut tokens = 0u32;
    let mut range: Range<usize> = 0..0;
    for round in rounds.iter().rev() {
        if keep != 0 {
            if round.finished {
                keep -= 1;
            }
            continue;
        }
        let too_big = tokens
            .checked_add(round.tokens)
            .is_none_or(|n| n > cfg.chunk_max);
        if round.protected
            || round.pointer
            || too_big
            || range.end.saturating_sub(round.range.start) > 256
        {
            if gain >= cfg.chunk_min {
                break;
            }
            (gain, tokens, range) = (0, 0, 0..0);
        }
        if round.protected || round.range.len() > 256 {
            continue;
        }
        if round.pointer {
            return Some(Cut {
                range: round.range.clone(),
                gain: round.gain,
                pointer: true,
            });
        }
        if round.tokens > cfg.chunk_max {
            continue;
        }
        if range.is_empty() {
            // 与 walkOffTail 一致，跳过独立的尾部助手与用户消息。
            if !round.finished {
                continue;
            }
            range.end = round.range.end;
        }
        range.start = round.range.start;
        tokens += round.tokens;
        gain += round.gain;
    }
    (gain >= cfg.chunk_min).then_some(Cut {
        range,
        gain,
        pointer: false,
    })
}
