// SPDX-License-Identifier: Apache-2.0
// 由 dsh-live-compact 06db77a5 penro-vault.js 的 readArchive 移植。
// 只切内存字符串，列号改为 Unicode 标量偏移。见 NOTICE。
use serde::Serialize;
use shenko_context_policy::estimate_tokens;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReadLine {
    pub line: usize,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ReadPage {
    pub total_lines: usize,
    pub offset: usize,
    pub lines: Vec<ReadLine>,
    pub next_offset: Option<usize>,
    pub next_column: Option<usize>,
    pub invalid_query: bool,
}

/// 行号从 1 开始，列从 0 开始。续读时原样传回两个游标和同一查询。
/// 保留 CR 和末尾空行。超过 512 个字符的查询显式拒绝，避免截断后误匹配。
pub fn read_page(
    text: &str,
    offset: usize,
    limit: usize,
    query: Option<&str>,
    column: Option<usize>,
) -> ReadPage {
    let offset = offset.max(1);
    let mut page = ReadPage {
        total_lines: text.split('\n').count(),
        offset,
        lines: vec![],
        next_offset: None,
        next_column: None,
        invalid_query: query.is_some_and(|q| q.chars().nth(512).is_some()),
    };
    if page.invalid_query || offset > page.total_lines || text.is_empty() {
        return page;
    }
    // 外层字段和最大宽度的十进制游标共不足 128 tokens。逐行计算 JSON 转义后的成本，
    // 每行独立向上取整且预留逗号，避免反复序列化已接受的行。
    let mut remaining = 3900 - 128;
    for (index, line) in text.split('\n').enumerate().skip(offset - 1) {
        if query.is_some_and(|q| !line.contains(q)) {
            continue;
        }
        let number = index + 1;
        if page.lines.len() == limit.clamp(1, 500) {
            page.next_offset = Some(number);
            break;
        }
        let start = if number == offset {
            column.unwrap_or(0)
        } else {
            0
        };
        let mut chars = line.chars();
        if start != 0 {
            chars.nth(start - 1);
        }
        let mut row = ReadLine {
            line: number,
            text: chars.by_ref().take(16_000).collect(),
        };
        let mut partial = !chars.as_str().is_empty();
        loop {
            let cost = serde_json::to_string(&row).map_or(u32::MAX, |s| estimate_tokens(&s) + 1);
            if cost <= remaining && (!partial || page.lines.is_empty()) {
                remaining -= cost;
                break;
            }
            page.next_offset = Some(number);
            if !page.lines.is_empty() {
                return page;
            }
            // 单个 Unicode 标量总能放入空页。每次至少缩小一半，绝不从字节中间切开。
            let half = row.text.chars().count() / 2;
            if let Some((end, _)) = row.text.char_indices().nth(half) {
                row.text.truncate(end);
            }
            partial = true;
        }
        if partial {
            page.next_offset = Some(number);
            page.next_column = Some(start + row.text.chars().count());
        }
        page.lines.push(row);
        if partial {
            break;
        }
    }
    page
}
