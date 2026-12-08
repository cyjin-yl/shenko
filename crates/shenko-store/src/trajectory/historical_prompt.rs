//! 旧 S0 没有分段表。只对能由旧格式与冻结事实定位的原文字节标注来源。
use super::{InspectInput, StepPerturbation, StepSystemPrompt};
use shenko_types::identity::{IdentityProfile, NamingOrigin};
use shenko_types::object::Digest;
use shenko_types::subject::PendingObligation;

const DEFINITIONS: &str = "\n\n当前实际注册的 native definitions：\n";
const CARDS: &str = "\n\n已安装的认知单元卡片（给你一些视角，不是命令；哪些此刻有用由你判断，可以采纳、改写或忽略。需要正文时按卡片给出的 unit_id 与 revision 用 cognition.unit.read 读取确切版本，正文不会自动注入）：\n";
const FRONTIER: &str = "\n\n持久义务工作前沿：开放总数 ";

struct Section<'a> {
    start: usize,
    end: usize,
    label: &'a str,
    source: String,
}

fn unique(text: &str, needle: &str) -> Option<usize> {
    let (start, after) = text.split_once(needle)?;
    (!after.contains(needle)).then_some(start.len())
}

// 用当时的身份格式和 S0 里的档案还原整段，只在字节完全相等时采用。
fn identity_text(profile: &IdentityProfile) -> String {
    let mut body = format!("\n\n## 你自己（身份 revision {}）\n", profile.revision);
    match (&profile.display_name, profile.naming) {
        (Some(name), NamingOrigin::SelfChosen) => body.push_str(&format!("你的名字是「{name}」，是你自己取的。\n")),
        (Some(name), _) => body.push_str(&format!("你的名字是「{name}」，由用户取的。\n")),
        (None, _) => body.push_str("你还没有名字。Shenko 只是你运行的框架名，不是你的名字。想好后可以单独一行输出 `[identity:name] 名字` 为自己取名。\n"),
    }
    if let Some(soul) = &profile.soul { body.push_str(&format!("你的灵魂（你自己对处事与自我的认识）：{soul}\n")); }
    else { body.push_str("你还没有写下自己的灵魂：一两句关于为人处事和自我认知的话。\n"); }
    if let Some(personality) = &profile.personality { body.push_str(&format!("你的性格：{personality}\n")); }
    body.push_str("这些都属于你，可以随反省改写：单独一行输出 `[identity:name] …`、`[identity:soul] …` 或 `[identity:personality] …`，从下一轮起生效。它们不改变上面的运行合同。");
    body
}

fn definition(line: &str) -> Option<(&str, u32)> {
    let address = line.strip_prefix("[delegate:")?.strip_suffix("] 后接该定义的 JSON 输入。")?;
    let (kind, version) = address.rsplit_once(':')?;
    if kind.is_empty() || kind.bytes().any(|b| b.is_ascii_whitespace() || b == b']' || b == b':') { return None; }
    Some((kind, version.parse().ok()?))
}

fn definitions<'a>(text: &str, end: usize, parts: &mut Vec<Section<'a>>) {
    let Some(start) = unique(&text[..end], DEFINITIONS) else { return; };
    let body = start + DEFINITIONS.len();
    let block = &text[body..end];
    let mut addresses = Vec::new();
    let mut offset = body;
    for line in block.split_inclusive('\n') {
        if let Some(address) = definition(line.trim_end_matches('\n')) { addresses.push((offset, address)); }
        offset += line.len();
    }
    if addresses.first().map(|entry| entry.0) != Some(body) || !block.ends_with('\n')
        || addresses.windows(2).any(|pair| pair[0].1 >= pair[1].1) { return; }
    parts.push(Section { start, end: body, label: "已注册工具目录", source: "NativeChildService · installed_prompt_sections".into() });
    for (index, &(start, (kind, version))) in addresses.iter().enumerate() {
        let end = addresses.get(index + 1).map_or(end, |entry| entry.0);
        parts.push(Section { start, end, label: "已注册工具", source: format!("{kind}@{version}") });
    }
}

fn catalog_section(text: &str) -> Option<Section<'static>> {
    let start = unique(text, CARDS)?;
    let rows = &text[start + CARDS.len()..];
    let mut lines = rows.split_inclusive('\n');
    let mut size = CARDS.len();
    let first = lines.next()?;
    if !first.starts_with("1. - ") { return None; }
    size += first.len();
    for line in lines {
        size += line.len();
        if line.starts_with("- ") { continue; }
        if line.starts_with("（共 ") && line.contains(" 个单元，") && line.contains("；目录修订 ")
            && line.contains("；轮转 ") && line.ends_with("）\n") {
            return Some(Section { start, end: start + size, label: "认知目录", source: "CognitionCatalog · disclosure_at".into() });
        }
        return None;
    }
    None
}

fn obligation_section(text: &str, obligations: &[PendingObligation]) -> Option<Section<'static>> {
    let start = unique(text, FRONTIER)?;
    let mut lines = text[start + FRONTIER.len()..].split_inclusive('\n');
    let header = lines.next()?;
    let (_, rest) = header.split_once(&format!("，本轮 {}，轮转起点 ", obligations.len()))?;
    if !rest.contains("。以下为预览；完整原文仍保留，未展示不表示完成或遗忘。") { return None; }
    let mut end = start + FRONTIER.len() + header.len();
    for obligation in obligations {
        let line = lines.next()?;
        let row: serde_json::Value = serde_json::from_str(line).ok()?;
        let digest = Digest::blake3(&serde_json::to_vec(obligation).ok()?);
        if row["body_digest"].as_str() != Some(&digest.0) || row["obligation_id"] != serde_json::json!(obligation.obligation_id) { return None; }
        end += line.len();
    }
    Some(Section { start, end, label: "持久义务工作前沿", source: "Store · obligation_frontier".into() })
}

pub(super) fn sections(frozen: &InspectInput<'_>, inputs: &[StepPerturbation]) -> Vec<StepSystemPrompt> {
    let text = &frozen.payload.system_prompt;
    let mut spans = Vec::new();
    if let Some(profile) = &frozen.identity && frozen.identity_provider_revision == "shenko.identity/default@1" {
        let identity = identity_text(profile);
        if let Some(start) = unique(text, &identity) {
            definitions(text, start, &mut spans);
            spans.push(Section { start, end: start + identity.len(), label: "身份", source: format!("{} · revision {}", frozen.identity_provider_revision, profile.revision) });
        }
    }
    spans.extend(catalog_section(text));
    spans.extend(obligation_section(text, &frozen.obligations));
    let events = if inputs.is_empty() { "\n[本轮待处置事件] 无（切勿输出 [dispose]）。\n".into() } else {
        let ids = inputs.iter().map(|i| i.event_id.as_str()).collect::<Vec<_>>().join(", ");
        format!("\n[本轮待处置事件] 仅以下 event_id 属于本轮（仅可对这些 ID 使用 [dispose]）：{ids}\n")
    };
    if let Some(prefix) = text.strip_suffix(&events) {
        spans.push(Section { start: prefix.len(), end: text.len(), label: "本轮事件边界", source: "shenko-subject · context_projection".into() });
    }
    spans.sort_by_key(|s| s.start);
    // 不让嵌在自由正文里的格式标记改变已验证段落的归属。
    let mut result = Vec::new();
    let mut offset = 0;
    let mut push = |start, end, label: &str, source: Option<String>| {
        if start < end { result.push(StepSystemPrompt { kind: "system_prompt".into(), label: label.into(), text: text[start..end].to_owned(), inserted_by: source, reason: None }); }
    };
    for span in spans {
        if span.start < offset { continue; }
        push(offset, span.start, if offset == 0 { "系统提示" } else { "其他系统材料（旧记录未标明来源）" }, None);
        push(span.start, span.end, span.label, Some(span.source));
        offset = span.end;
    }
    push(offset, text.len(), if offset == 0 { "系统提示" } else { "其他系统材料（旧记录未标明来源）" }, None);
    result
}
