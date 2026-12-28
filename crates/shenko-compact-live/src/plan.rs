// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Merkyor
// dsh-live-compact 06db77a5 plan.js 的文本分类与覆盖否决，改用有界、单遍匹配。
use regex::Regex;
use std::{collections::HashSet, sync::LazyLock};

pub(crate) fn pattern(source: &str) -> Regex {
    Regex::new(source).unwrap_or_else(|err| panic!("无效的静态正则 {source}: {err}"))
}

static OBLIGATION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)\b(?:must|never|do not|don't|required|requires|preserve|preserving|shall not)\b|必须|不要|禁止|不能|不得|只能|保留",
    )
});
static FAILURE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)(?:error|exception)\b|\b(?:fail(?:ed|ure)?|fatal|panic|traceback|cause|TS\d+|HTTP [45]\d\d)\b|失败|错误|异常",
    )
});
static DECISION: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"(?i)方案\s*[a-z0-9]|采用|选用|固定为|改用|切换到|定为|决定|选择|还是.{0,48}[？?]|\b(?:pinned\s+to|decid(?:e|ed|es)|adopt(?:ed|s)?|selected|choose|chosen|will\s+use|must\s+use)\b",
    )
});
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    pattern(
        r"^(?:diff --git|index [0-9a-f]{4,}|@@ |--- |\+\+\+ |def |class |function |fn |pub |impl |import |export |#include |package |const |let |var |async |return |\||\$\$|arxiv:|doi:)",
    )
});
static EVIDENCE: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"(?i)background job |\bjob[_-]?id\b|后台任务"));

/// 正文中的状态只作为原始证据保留，不据此推断委托的执行结果。
pub(crate) fn receipt_status(line: &str) -> bool {
    static STATUS: LazyLock<Regex> = LazyLock::new(|| {
        pattern(
            r#"(?i)\[exit code:|\[command finished with exit code|\b(?:status(?:[_-]?code)?|outcome|is[_-]?error|(?:exit|error|http)[_-]?code|code)\b["']?\s*[:=]|\bHTTP(?:/\d(?:\.\d)?)?\s+\d{3}\b"#,
        )
    });
    STATUS.is_match(line)
}
// 先按字符边界分词，只在长度受限的单个标识符上匹配。
static TOKEN: LazyLock<Regex> =
    LazyLock::new(|| pattern(r"^[a-zA-Z][a-zA-Z0-9]*(?:[A-Z_-][a-z0-9]+)+$"));
static PATH: LazyLock<Regex> = LazyLock::new(|| {
    pattern(r"^[~./a-zA-Z0-9_-]+\.(?:py|js|ts|tsx|go|rs|java|c|h|cc|cpp|md|json|toml|yml|yaml)$")
});

/// 文本回执能提示失败，但不能单凭工具输出里的零退出码放宽归档门槛。
pub(crate) fn exit_code(text: &str) -> Option<i32> {
    let last = text.trim_end().lines().next_back()?.trim();
    let value = last.strip_prefix("exit_code=").or_else(|| {
        let body = last.strip_suffix(']')?;
        body.strip_prefix("[exit code:")
            .or_else(|| body.strip_prefix("[Command finished with exit code "))
    })?;
    value.trim().parse().ok()
}

#[derive(Default)]
pub(crate) struct Plan<'a> {
    names: HashSet<&'a str>,
    highlighted: HashSet<&'a str>,
    total: usize,
    uncovered: usize,
    fence: bool,
}

impl<'a> Plan<'a> {
    /// 只在第二次出现时摘录标识符所在行，避免重复日志耗尽硬行预算。
    pub fn hard(&mut self, line: &'a str) -> bool {
        if OBLIGATION.is_match(line)
            || FAILURE.is_match(line)
            || EVIDENCE.is_match(line)
            || receipt_status(line)
        {
            return true;
        }
        let mut keep = false;
        for token in line.split(|c: char| !c.is_ascii_alphanumeric() && !"~./_-`".contains(c)) {
            let name = token.trim_matches('`');
            if !(4..=160).contains(&name.len()) {
                continue;
            }
            let identifier =
                (token.starts_with('`') && token.ends_with('`')) || TOKEN.is_match(name);
            if PATH.is_match(name) || (identifier && !self.names.insert(name)) {
                keep |= self.highlighted.insert(name);
            }
        }
        keep
    }

    pub fn assistant(&mut self, line: &'a str) -> Option<bool> {
        // 决策脱离原来的限定条件会改变意义，保留整个区间供其它策略处理。
        if DECISION.is_match(line) {
            return None;
        }
        let hard = self.hard(line);
        let delimiter = line.starts_with("```");
        self.fence ^= delimiter;
        let code = delimiter || self.fence || CODE.is_match(line);
        let chars = line.chars().count();
        self.total += chars;
        if !hard && !code && !padding(line) {
            self.uncovered += chars;
        }
        Some(hard || (code && chars <= 240))
    }

    pub fn covered(&self) -> bool {
        self.uncovered < 20_000 && self.uncovered * 5 < self.total.max(1)
    }

    pub fn end_message(&mut self) {
        self.fence = false;
    }
}

fn padding(line: &str) -> bool {
    let mut tokens = line.split_whitespace().take(100);
    let mut names = HashSet::new();
    let mut count = 0;
    for token in tokens.by_ref() {
        names.insert(token);
        if names.len() > 3 {
            return false;
        }
        count += 1;
    }
    count >= 8
}
