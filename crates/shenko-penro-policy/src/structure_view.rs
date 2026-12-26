// SPDX-License-Identifier: Apache-2.0
// Derived from Penro Loop v1.2.0 by Xiangjin Xie (muzhi-xie/penro-loop), adapted in DSH Live Compact v1.3.1.
// Modified for Shenko: ported from JavaScript to Rust (crates/shenko-penro-policy), 2026.

//! 保留 JSON 词素和原始空白的归档视图。所有长度阈值以 UTF-8 字节计，分块只在字符边界进行。
use serde_json::Value;
use std::collections::HashMap;

const PARTS: &str = "@@body-parts ";
const LAYOUT: &str = "@@json-layout ";
const LITERAL: &str = "@@literal-body ";
const CONTINUED: &str = "@@continued ";

/// 只在 ASCII 分隔符处切片。字符串中的反斜杠和其后一个字节一并跳过。
fn lex(text: &str) -> impl Iterator<Item = (usize, &str)> {
    let bytes = text.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        let start = i;
        match *bytes.get(i)? {
            b'"' => {
                i += 1;
                while let Some(&c) = bytes.get(i) {
                    i += 1;
                    if c == b'"' {
                        break;
                    }
                    if c == b'\\' && i < bytes.len() {
                        i += 1;
                    }
                }
            }
            b'{' | b'}' | b'[' | b']' | b',' | b':' => i += 1,
            _ => {
                while bytes
                    .get(i)
                    .is_some_and(|b| !b.is_ascii_whitespace() && !b"{}[],:\"".contains(b))
                {
                    i += 1;
                }
            }
        }
        Some((start, &text[start..i]))
    })
}

pub fn pretty(text: &str) -> String {
    if text.starts_with(PARTS) || text.starts_with(LAYOUT) || text.starts_with(LITERAL) {
        return format!("{LITERAL}{}", Value::String(text.into()));
    }
    if !text.trim_start().starts_with(['[', '{']) || serde_json::from_str::<Value>(text).is_err() {
        return text.into();
    }
    let mut gaps = vec![];
    let mut formatted = String::new();
    let (mut depth, mut previous, mut offset, mut count) = (0usize, "", 0, 0);
    for (index, (start, token)) in lex(text).enumerate() {
        if start > offset {
            gaps.push((index, &text[offset..start]));
        }
        offset = start + token.len();
        count = index + 1;
        let closing = matches!(token, "]" | "}");
        if closing {
            depth -= 1;
        }
        let opened = matches!(previous, "{" | "[");
        if (closing && !opened) || (!closing && (opened || previous == ",")) {
            formatted.push('\n');
            for _ in 0..depth {
                formatted.push_str("  ");
            }
        } else if previous == ":" {
            formatted.push(' ');
        }
        formatted.push_str(token);
        if matches!(token, "{" | "[") {
            depth += 1;
        }
        previous = token;
    }
    if offset < text.len() {
        gaps.push((count, &text[offset..]));
    }
    if formatted == text {
        return formatted;
    }
    format!("{LAYOUT}{}\n{formatted}", serde_json::json!(gaps))
}

fn as_text(value: &Value) -> String {
    match value {
        Value::Null => String::new(),
        Value::String(text) => text.clone(),
        _ => value.to_string(),
    }
}

/// 字符串内容按原始词素美化，结构化消息块按类型展开。
pub fn render(content: &Value) -> String {
    let Some(blocks) = content.as_array() else {
        return pretty(&as_text(content));
    };
    let formatted = |v: &Value| serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string());
    let mut parts = Vec::new();
    for block in blocks {
        match block["type"].as_str() {
            Some("text") => parts.push(pretty(&as_text(&block["text"]))),
            Some("tool-call" | "tool_call") => {
                let args = &block["arguments"];
                parts.push(format!("tool: {}", as_text(&block["name"])));
                parts.push(args.as_str().map_or_else(|| formatted(args), pretty));
            }
            _ => parts.push(formatted(block)),
        }
    }
    let body = parts.join("\n");
    if parts.len() > 1
        && parts
            .iter()
            .any(|s| s.starts_with(LAYOUT) || s.starts_with(LITERAL))
    {
        // 先还原归档续行，再按各块的逻辑行数分派布局。正文里的标记不充当分隔符。
        let lengths: Vec<_> = parts.iter().map(|s| s.split('\n').count()).collect();
        format!("{PARTS}{}\n{body}", serde_json::json!(lengths))
    } else {
        body
    }
}

fn reserved(line: &str) -> bool {
    line.starts_with(CONTINUED)
        || line
            .strip_prefix("@@ ")
            .and_then(|s| s.strip_prefix(['r', 'x']))
            .is_some_and(|s| {
                let rest = s.trim_start_matches(|c: char| c.is_ascii_digit());
                rest.len() < s.len() && rest.starts_with(" revision=")
            })
}

fn encode_part(
    part: &str,
    tokens: &dyn Fn(&str) -> usize,
    parts: &mut Vec<String>,
) -> Result<(), String> {
    let encoded = Value::String(part.into()).to_string();
    if tokens(&format!("{encoded}\n")) <= 2048 {
        parts.push(encoded);
        return Ok(());
    }
    let mid = part.chars().count() / 2;
    if mid == 0 {
        return Err("Token estimator exceeds archive line budget".into());
    }
    let cut = part.char_indices().nth(mid).map_or(part.len(), |(i, _)| i);
    encode_part(&part[..cut], tokens, parts)?;
    encode_part(&part[cut..], tokens, parts)
}

/// 对已经 render 或 pretty 的内容进行归档分行，宿主可提供自己的 token 估算器。
pub fn readable_lines(rendered: &str, tokens: impl Fn(&str) -> usize) -> Result<String, String> {
    let mut output = vec![];
    for line in rendered.split('\n') {
        if line.len() < 3000 && tokens(&format!("{line}\n")) <= 2048 && !reserved(line) {
            output.push(line.to_owned());
            continue;
        }
        let mut parts = vec![];
        let mut start = 0;
        for (i, c) in line.char_indices() {
            let end = i + c.len_utf8();
            if end - start >= 1000 {
                encode_part(&line[start..end], &tokens, &mut parts)?;
                start = end;
            }
        }
        if start < line.len() {
            encode_part(&line[start..], &tokens, &mut parts)?;
        }
        output.push(format!("{CONTINUED}{}", parts.len()));
        output.extend(parts);
    }
    Ok(output.join("\n"))
}

pub fn readable(text: &str) -> Result<String, String> {
    readable_lines(&pretty(text), |line| line.len().div_ceil(3))
}

pub fn recover_body(view: &str) -> Result<String, String> {
    let mut input = view.split('\n');
    let mut lines = Vec::new();
    while let Some(line) = input.next() {
        if let Some(digits) = line
            .strip_prefix(CONTINUED)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
        {
            let count = digits.parse::<usize>().map_err(|e| e.to_string())?;
            let mut joined = String::new();
            for _ in 0..count {
                let part = input.next().ok_or("Truncated @@continued block")?;
                joined.push_str(&serde_json::from_str::<String>(part).map_err(|e| e.to_string())?);
            }
            lines.push(joined);
        } else {
            lines.push(line.to_owned());
        }
    }
    let Some(header) = lines[0].strip_prefix(PARTS) else {
        return recover_part(&lines);
    };
    let lengths: Vec<usize> = serde_json::from_str(header).map_err(|e| e.to_string())?;
    let mut rest = &lines[1..];
    let mut parts = Vec::new();
    for len in lengths {
        if len == 0 || len > rest.len() {
            return Err("Invalid archive block length".into());
        }
        parts.push(recover_part(&rest[..len])?);
        rest = &rest[len..];
    }
    if !rest.is_empty() || parts.is_empty() {
        return Err("Invalid archive block count".into());
    }
    Ok(parts.join("\n"))
}

fn recover_part(lines: &[String]) -> Result<String, String> {
    if let Some(literal) = lines[0].strip_prefix(LITERAL) {
        let mut decoded: String = serde_json::from_str(literal).map_err(|e| e.to_string())?;
        for line in &lines[1..] {
            decoded.push('\n');
            decoded.push_str(line);
        }
        return Ok(decoded);
    } else if let Some(metadata) = lines[0]
        .strip_prefix(LAYOUT)
        .filter(|m| m.starts_with('[') && m.ends_with(']'))
    {
        let gaps: Vec<(usize, String)> =
            serde_json::from_str(metadata).map_err(|e| e.to_string())?;
        let gaps: HashMap<_, _> = gaps.into_iter().collect();
        let formatted = lines[1..].join("\n");
        let mut original = String::new();
        let mut count = 0;
        for (index, (_, token)) in lex(&formatted).enumerate() {
            if let Some(gap) = gaps.get(&index) {
                original.push_str(gap);
            }
            original.push_str(token);
            count = index + 1;
        }
        if let Some(gap) = gaps.get(&count) {
            original.push_str(gap);
        }
        return Ok(original);
    }
    Ok(lines.join("\n"))
}
