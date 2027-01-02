//! One parsed model result shared by every consumer. Raw bytes remain in CAS.
use crate::{identity::IdentityChange, ids::EntityId, object::ObjectRef};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutputSpan {
    pub start: usize,
    pub end: usize,
    pub line: u64,
}

/// The standalone line that closes a visible turn under the sealed
/// output-end contract. One definition: the subject parsers strip it and the
/// Store re-derives the visible text from the sealed response at S1.
pub const TURN_END: &str = "[end]";

/// If `line` starts with an optional CommonMark paragraph indent (0–3 ASCII
/// spaces), the literal `[end]` marker, and at least two ASCII spaces or a tab
/// followed by non-whitespace text, return the byte offset inside `line` where
/// the real body begins.
///
/// Requiring two+ spaces or a tab distinguishes leaked leading `[end]  正文`
/// residuals from ordinary prose sentences whose subject is `[end]`.
pub fn leading_inline_turn_end_body_offset(line: &str) -> Option<usize> {
    let content = control_line_content(line)?;
    let after = content.strip_prefix(TURN_END)?;
    let bytes = after.as_bytes();
    let mut idx = 0;
    let mut spaces = 0usize;
    let mut has_tab = false;
    while idx < bytes.len() {
        match bytes[idx] {
            b' ' => {
                spaces += 1;
                idx += 1;
            }
            b'\t' => {
                has_tab = true;
                idx += 1;
            }
            _ => break,
        }
    }
    if !(spaces >= 2 || has_tab) || after[idx..].trim().is_empty() {
        return None;
    }
    let content_offset = line.len() - content.len();
    Some(content_offset + TURN_END.len() + idx)
}

/// Extract the visible body of a native `tool_calls` model response.
///
/// When `require_end` is true, enforces the sealed output-end contract via
/// [`require_turn_end`] (missing standalone `[end]` without following tool
/// calls fails with `MODEL_RESULT_INCOMPLETE`, and non-whitespace content
/// after a standalone `[end]` line fails with `CONTROL_PROTOCOL_INVALID`).
///
/// When `require_end` is false, strips top-level standalone `[end]` control
/// lines outside CommonMark literal ranges and any leading inline `[end]  ` /
/// `[end]\t` residual before the first visible text, matching the live
/// `ControlGate::turn_end_only` stream projection.
pub fn extract_native_visible_text(
    raw: &str,
    calls_follow: bool,
    require_end: bool,
) -> Result<String, crate::error::ShenkoError> {
    if require_end {
        require_turn_end(raw, calls_follow)
    } else {
        Ok(strip_native_turn_end(raw))
    }
}

/// Strip residual top-level `[end]` markers from native visible text when the
/// strict output-end contract is not required for the turn.
pub fn strip_native_turn_end(raw: &str) -> String {
    strip_native_turn_end_from(raw, 0, false)
}

/// Strip residual top-level `[end]` markers from `&raw[from..]`, classifying
/// CommonMark literal ranges (fenced code blocks, blockquotes, reference link
/// definitions such as `[end]: /spec`) against the complete document `raw`.
pub fn strip_native_turn_end_from(raw: &str, from: usize, mut seen_visible: bool) -> String {
    let source = OutputSource::new(raw);
    let mut out = String::with_capacity(raw.len().saturating_sub(from));
    let mut offset = from;
    for chunk in raw[from..].split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        let start = offset;
        offset += chunk.len();
        if control_line_content(line).is_some_and(|content| content.trim_end() == TURN_END)
            && source.is_control_line(start, line)
        {
            continue;
        }
        if !seen_visible {
            if let Some(body_offset) = leading_inline_turn_end_body_offset(line)
                && source.is_control_line(start, line)
            {
                out.push_str(&chunk[body_offset..]);
                seen_visible = true;
                continue;
            }
            if !line.trim().is_empty() {
                seen_visible = true;
            }
        }
        out.push_str(chunk);
    }
    out
}

/// The sealed output-end contract. The model closes its visible content with
/// the same standalone `[end]` control line the legacy parser requires, and a
/// result without it stays incomplete. Content after the end line is refused
/// exactly as the legacy parser refuses it, and the returned text never
/// carries the end line itself.
/// One provider response carries its visible content before its tool calls,
/// so a turn that calls tools closes its content first and issues the calls
/// after it. The line keeps the same whitespace tolerance as every other
/// control line: up to three leading spaces and trailing whitespace are
/// accepted, while a four-space indent or a tab keeps the line literal.
///
/// The end line shows that a provider did not stop in the middle of the text.
/// A tool call that follows the text shows the same, so `calls_follow` accepts
/// the turn without the line.
pub fn require_turn_end(raw: &str, calls_follow: bool) -> Result<String, crate::error::ShenkoError> {
    use crate::error::{ErrorScope, ProtocolError, RetryStrategy};

    let invalid = |line: u64, reason: &str| -> crate::error::ShenkoError {
        ProtocolError::new("CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision)
            .with_details(serde_json::json!({"line":line,"reason":reason,"protocol":3}))
            .into()
    };
    let source = OutputSource::new(raw);
    let mut offset = 0;
    let mut ended_at = None;
    let mut leading_strip: Option<std::ops::Range<usize>> = None;
    let mut seen_visible = false;
    for (index, chunk) in raw.split_inclusive('\n').enumerate() {
        let line_no = index as u64 + 1;
        let line = chunk.trim_end_matches(['\r', '\n']);
        let start = offset;
        offset += chunk.len();
        if ended_at.is_some() {
            if !line.trim().is_empty() {
                return Err(invalid(line_no, "结束行之后仍有内容，请把结束行放在所有正文和工具调用之后。"));
            }
            continue;
        }
        if control_line_content(line).is_some_and(|content| content.trim_end() == TURN_END)
            && source.is_control_line(start, line)
        {
            ended_at = Some(start);
            continue;
        }
        if !seen_visible {
            if let Some(body_offset) = leading_inline_turn_end_body_offset(line)
                && source.is_control_line(start, line)
            {
                leading_strip = Some(start..(start + body_offset));
                seen_visible = true;
            } else if !line.trim().is_empty() {
                seen_visible = true;
            }
        }
    }
    let prefix = match ended_at {
        Some(start) => &raw[..start],
        None if calls_follow => raw,
        None => {
            return Err(ProtocolError::new(
                "MODEL_RESULT_INCOMPLETE",
                ErrorScope::Request,
                RetryStrategy::NewRevision,
            )
            .with_details(serde_json::json!({
                "reason": format!("没有收到本轮要求的结束行。同一次回复的正文总是排在工具调用之前：请写出完整可见正文，在正文最后单独一行写 {TURN_END}，然后再发起本轮的工具调用。"),
            }))
            .into());
        }
    };
    Ok(match leading_strip {
        Some(range) => format!("{}{}", &prefix[..range.start], &prefix[range.end..]),
        None => prefix.to_owned(),
    })
}

/// Return a control line's content after CommonMark's optional paragraph
/// indentation. Up to three leading spaces do not form an indented code block;
/// four spaces or a tab keep the line literal. This is parser tolerance only:
/// the model-visible contract still asks for controls at column zero.
pub fn control_line_content(line: &str) -> Option<&str> {
    let content = line.trim_start_matches(' ');
    if line.len() - content.len() > 3 || content.starts_with('\t') {
        None
    } else {
        Some(content)
    }
}

/// Source-level control boundaries shared by complete decoders and streams.
/// This classifies syntax only; the subject/child decoder still owns the
/// control's schema, authority and canonical public text.
pub struct OutputSource<'a> {
    source: &'a str,
    literal_ranges: std::cell::OnceCell<Vec<std::ops::Range<usize>>>,
}

impl<'a> OutputSource<'a> {
    pub fn new(source: &'a str) -> Self {
        Self { source, literal_ranges: std::cell::OnceCell::new() }
    }

    fn literal_ranges(&self) -> &[std::ops::Range<usize>] {
        self.literal_ranges.get_or_init(|| {
            use pulldown_cmark::{Event, Parser, Tag};

            let mut literal_ranges: Vec<_> = Parser::new(self.source)
                .into_offset_iter()
                .filter_map(|(event, range)| match event {
                    Event::Start(
                        Tag::BlockQuote(_)
                        | Tag::List(_)
                        | Tag::CodeBlock(_)
                        | Tag::HtmlBlock
                        | Tag::Link { .. }
                        | Tag::Image { .. },
                    )
                    | Event::Code(_)
                    | Event::InlineHtml(_) => Some(range),
                    _ => None,
                })
                .collect();
            literal_ranges.sort_unstable_by_key(|range| range.start);
            // Merge nested/overlapping ranges once, so each line lookup is a
            // binary search rather than a new Markdown parse or a linear scan.
            let mut kept = 0;
            for index in 0..literal_ranges.len() {
                let start = literal_ranges[index].start;
                let end = literal_ranges[index].end;
                if kept > 0 && start <= literal_ranges[kept - 1].end {
                    literal_ranges[kept - 1].end = literal_ranges[kept - 1].end.max(end);
                } else {
                    literal_ranges[kept] = start..end;
                    kept += 1;
                }
            }
            literal_ranges.truncate(kept);
            literal_ranges
        })
    }

    /// `offset` and `line` refer to the same source line; `line` omits CR/LF.
    /// Lazy quote/list continuations and resolved reference links are literal
    /// according to CommonMark, even when their bytes begin at column zero.
    pub fn is_control_line(&self, offset: usize, line: &str) -> bool {
        let Some(content) = control_line_content(line) else {
            return false;
        };
        let content_offset = offset + line.len() - content.len();
        let tag = content.strip_prefix('[')
            .and_then(|value| value.split_once(']').map(|(header, _)| header));
        let markdown_reference = content.split_once(']')
            .is_some_and(|(_, suffix)| suffix.starts_with(['(', '[', ':']));
        let candidate = !markdown_reference && (
            tag.is_some_and(|header| {
                // Only the structural tag has an alphabet. The decoder and
                // owning channel resolve the remaining fields, including
                // opaque platform reply identities.
                let name = header.split_once(':').map_or(header, |(name, _)| name);
                name.bytes().next().is_some_and(|byte| byte.is_ascii_alphabetic())
                    && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte))
            })
            || (tag.is_none() && content.strip_prefix('[')
                .is_some_and(|value| value.bytes().next().is_some_and(|byte| byte.is_ascii_lowercase())))
            || content.starts_with("dispatch:")
        );
        if !candidate {
            return false;
        }
        let literal_ranges = self.literal_ranges();
        let preceding = literal_ranges.partition_point(|range| range.start <= content_offset);
        preceding == 0 || !literal_ranges[preceding - 1].contains(&content_offset)
    }

    /// Raw-source bound whose display classification cannot change when a
    /// stream grows. A later reference definition or lazy block continuation
    /// can change an earlier apparent control into literal data. Until EOF,
    /// retain the tail from the first possible control instead of publishing
    /// text that would later need to be deleted, inserted or reparsed by UI.
    /// The stream owner keeps the complete source; EOF fixes every boundary.
    pub fn stable_prefix_end(&self, eof: bool) -> usize {
        if eof {
            return self.source.len();
        }
        let mut offset = 0;
        for chunk in self.source.split_inclusive('\n') {
            let line = chunk.trim_end_matches(['\r', '\n']);
            let possible = control_line_content(line);
            let bracket = possible.is_some_and(|content| {
                content.strip_prefix('[').is_some_and(|tail| {
                    tail.is_empty() || tail.bytes().next().is_some_and(|byte| byte.is_ascii_alphabetic())
                })
            });
            let dispatch = possible.is_some_and(|content| {
                !content.is_empty()
                    && (content.starts_with("dispatch:")
                        || (!chunk.ends_with('\n') && "dispatch:".starts_with(content)))
            });
            let partial_indent = !chunk.ends_with('\n') && possible.is_some_and(str::is_empty);
            if bracket || dispatch || partial_indent {
                return offset;
            }
            offset += chunk.len();
        }
        self.source.len()
    }
}

/// The sealed format version of a publication target.
pub const PUBLICATION_TARGET_SCHEMA_VERSION: u32 = 2;
/// 平台引用由独立参数携带，正文不参与选择原消息。
pub const STRUCTURED_PUBLICATION_TARGET_VERSION: u32 = 3;

/// Resolved reply destination: which registered channel, which of its
/// audience kinds and which account scope a reply control addresses.
///
/// `id` is an OPAQUE platform identity. A QQ number, an official OpenID, a
/// Feishu `chat_id` and an iLink context token are different namespaces; the
/// core stores them as strings and only the owning plugin interprets them
///  `account` is the account/tenant namespace that owns
/// the conversation; `tenant` and `conversation` carry the platform's own
/// namespaces when it has them.
///
/// The record is explicitly versioned: `schema_version` is part of the sealed
/// bytes. Older sealed records (a numeric id, or the pre-plugin
/// `kind:"<channel>_<audience>"` form) are NOT accepted by this reader —
/// they are converted by the explicit Store migration, which writes the
/// versioned successor. There is no unversioned alias.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PublicationTarget {
    pub schema_version: u32,
    pub channel: String,
    pub kind: String,
    pub id: String,
    /// The account namespace that owns the conversation. An empty string marks
    /// an unscoped record (only produced by the migration of an old target);
    /// only a plugin bound to exactly one account may serve it, and it records
    /// the account it actually used.
    pub account: String,
    pub tenant: Option<String>,
    pub conversation: Option<String>,
    /// 原消息的平台 ID，与会话及新发消息的回执 ID 各自独立。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_message_id: Option<String>,
    /// 随消息发送的一张图片，按主体写下的原样保存：本会话消息的 ID、https 地址或 `/home` 下的路径。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// 是否在群聊或频道中触发 `@全体成员` 提醒。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mention_all: bool,
}

impl PublicationTarget {
    /// A scoped target for one account.
    pub fn new(
        channel: impl Into<String>,
        kind: impl Into<String>,
        id: impl Into<String>,
        account: impl Into<String>,
    ) -> Self {
        Self {
            schema_version: PUBLICATION_TARGET_SCHEMA_VERSION,
            channel: channel.into(),
            kind: kind.into(),
            id: id.into(),
            account: account.into(),
            tenant: None,
            conversation: None,
            reply_to_message_id: None,
            image: None,
            mention_all: false,
        }
    }

    /// Add the platform's own tenant/conversation namespaces.
    pub fn with_scope(
        mut self,
        tenant: Option<String>,
        conversation: Option<String>,
    ) -> Self {
        self.tenant = tenant;
        self.conversation = conversation;
        self
    }

    /// 标记这次发送以结构化参数选择原消息。省略时表示向会话主动发言。
    pub fn with_message_reference(mut self, message_id: Option<String>) -> Self {
        self.schema_version = STRUCTURED_PUBLICATION_TARGET_VERSION;
        self.reply_to_message_id = message_id;
        self
    }

    /// 附带一张图片。只用于结构化目标。
    pub fn with_image(mut self, image: Option<String>) -> Self {
        if image.is_some() {
            self.schema_version = STRUCTURED_PUBLICATION_TARGET_VERSION;
        }
        self.image = image;
        self
    }

    /// 标记是否触发 `@全体成员`。只用于结构化目标。
    pub fn with_mention_all(mut self, mention_all: bool) -> Self {
        if mention_all {
            self.schema_version = STRUCTURED_PUBLICATION_TARGET_VERSION;
        }
        self.mention_all = mention_all;
        self
    }

    /// Convert one older sealed target into the versioned successor.
///
    /// This is the ONLY reader of the pre-v2 shapes and it exists for the
    /// explicit Store migration. It never guesses an account scope: an old
    /// record carried none, so the migrated target stays unscoped.
    pub fn read_legacy(value: &serde_json::Value) -> Option<Self> {
        let id = match value.get("id") {
            Some(serde_json::Value::Number(number)) => number.to_string(),
            Some(serde_json::Value::String(text)) if !text.is_empty() => text.clone(),
            _ => return None,
        };
        let (channel, kind) = match (
            value.get("channel").and_then(serde_json::Value::as_str),
            value.get("kind").and_then(serde_json::Value::as_str),
        ) {
            (Some(channel), Some(kind)) if !channel.is_empty() && !kind.is_empty() => {
                (channel.to_owned(), kind.to_owned())
            }
            // Pre-plugin form: the closed enum was stored as one tag.
            (None, Some(kind)) => {
                let (channel, kind) = kind.split_once('_')?;
                if channel.is_empty() || kind.is_empty() {
                    return None;
}
                (channel.to_owned(), kind.to_owned())
            }
            _ => return None,
        };
        Some(Self {
            schema_version: PUBLICATION_TARGET_SCHEMA_VERSION,
            channel,
            kind,
            id,
            account: String::new(),
            tenant: None,
            conversation: None,
            reply_to_message_id: None,
            image: None,
            mention_all: false,
                })
    }
}

impl<'de> Deserialize<'de> for PublicationTarget {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Repr {
            schema_version: u32,
                channel: String,
                kind: String,
            id: String,
            account: String,
            #[serde(default)]
            tenant: Option<String>,
            #[serde(default)]
            conversation: Option<String>,
            #[serde(default)]
            reply_to_message_id: Option<String>,
            #[serde(default)]
            image: Option<String>,
            #[serde(default)]
            mention_all: bool,
        }
        let repr = Repr::deserialize(deserializer)?;
        if !matches!(repr.schema_version, PUBLICATION_TARGET_SCHEMA_VERSION | STRUCTURED_PUBLICATION_TARGET_VERSION) {
            return Err(serde::de::Error::custom(format!(
                "unsupported publication target schema version {}",
                repr.schema_version
            )));
        }
        if repr.channel.is_empty() || repr.kind.is_empty() || repr.id.is_empty() {
            return Err(serde::de::Error::custom(
                "publication target needs channel, kind and id",
            ));
        }
        if repr.reply_to_message_id.iter().chain(&repr.image).any(|id| id.trim().is_empty()
            || repr.schema_version != STRUCTURED_PUBLICATION_TARGET_VERSION || repr.account.is_empty()) {
            return Err(serde::de::Error::custom("invalid scoped message reference"));
        }
        if repr.mention_all
            && (repr.schema_version != STRUCTURED_PUBLICATION_TARGET_VERSION
                || repr.account.is_empty())
        {
            return Err(serde::de::Error::custom("invalid scoped mention_all"));
        }
        Ok(Self {
            schema_version: repr.schema_version,
            channel: repr.channel,
            kind: repr.kind,
            id: repr.id,
            account: repr.account,
            tenant: repr.tenant,
            conversation: repr.conversation,
            reply_to_message_id: repr.reply_to_message_id,
            image: repr.image,
            mention_all: repr.mention_all,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ModelChildReplyGrant, OutputSource, PublicationTarget, require_turn_end};

    /// One provider response carries its visible content before its tool
    /// calls, so a native turn closes its content with the end line and issues
    /// the calls after it. The line keeps the same whitespace tolerance as
    /// every other control line.
    #[test]
    fn turn_end_line_tolerates_indent_and_trailing_space() {
        for padded in [
            "[end]",
            " [end]",
            "  [end]",
            "   [end]",
            "[end] ",
            "[end]  ",
            "  [end] \n",
        ] {
            let raw = format!("结论已写完。\n{padded}");
            assert_eq!(
                require_turn_end(&raw, false).expect("an end line with up to three leading or trailing spaces closes the turn"),
                "结论已写完。\n",
                "{raw:?}"
            );
        }
        // Four spaces and a tab keep the line literal CommonMark, so the turn
        // stays incomplete rather than closing mid-code-block.
        for literal in ["    [end]", "\t[end]"] {
            let raw = format!("结论已写完。\n{literal}");
            assert_eq!(require_turn_end(&raw, true).expect("a call that follows closes the text"), raw);
            let error = require_turn_end(&raw, false).expect_err("an indented end line is not a control line");
            assert!(
                matches!(&error, crate::error::ShenkoError::Protocol(error) if error.code == "MODEL_RESULT_INCOMPLETE"),
                "{raw:?}: {error:?}"
            );
        }
    }

    #[test]
    fn turn_end_refuses_content_after_the_end_line() {
        let raw = "结论已写完。\n[end]\n补充说明";
        let error = require_turn_end(raw, true).expect_err("content after the end line is refused");
        assert!(
            matches!(&error, crate::error::ShenkoError::Protocol(error) if error.code == "CONTROL_PROTOCOL_INVALID"),
            "{raw:?}: {error:?}"
        );
    }

    #[test]
    fn control_boundaries_preserve_commonmark_literals() {
        let raw = concat!(
            "```text\n[tool:literal:1] {}\n```\n\n",
            " ```text\n[tool:literal:1] {}\n ```\n\n",
            "> quoted example\n[reply] lazy quote data\n\n",
            "> quoted example\n [reply] indented lazy quote data\n\n",
            "- listed example\n[ask] lazy list data\n\n",
            "- listed example\n [ask] indented lazy list data\n\n",
            "`inline\n[reply] code data\n`\n\n",
            "Example <!--\n[tool:literal:1] {}\n[remember] comment data\n-->\n\n",
            "[remember] link data\n\n[remember]: /evidence\n\n",
            " [tool:space-one:1] {}\n\n",
            "  [tool:space-two:1] {}\n\n",
            "   [tool:space-three:1] {}\n\n",
            "    [tool:literal:1] {}\n\n",
            "\t[tool:literal:1] {}\n\n",
            "[tool:actual:1] {}\n",
        );
        let source = OutputSource::new(raw);
        let mut offset = 0;
        let controls: Vec<_> = raw.split_inclusive('\n').filter_map(|chunk| {
            let start = offset;
            offset += chunk.len();
            let line = chunk.trim_end_matches(['\r', '\n']);
            source.is_control_line(start, line).then_some(line)
        }).collect();
        assert_eq!(controls, vec![
            " [tool:space-one:1] {}",
            "  [tool:space-two:1] {}",
            "   [tool:space-three:1] {}",
            "[tool:actual:1] {}",
        ]);
    }

    #[test]
    fn complete_decoder_keeps_lazy_quote_and_list_continuations_literal() {
        for raw in [
            "> 引言\n  [reply:private:10001] 正文\n",
            "- 条目\n [remember] 记一笔\n",
        ] {
            let source = OutputSource::new(raw);
            let mut offset = 0;
            let controls: Vec<_> = raw
                .split_inclusive('\n')
                .filter_map(|chunk| {
                    let start = offset;
                    offset += chunk.len();
                    let line = chunk.trim_end_matches(['\r', '\n']);
                    source.is_control_line(start, line).then_some(line)
                })
                .collect();
            assert!(controls.is_empty(), "{raw:?}: {controls:?}");
        }
    }

    #[test]
    fn streamed_reference_tail_stays_unpublished_until_eof() {
        let prose = "观察记录\n";
        let prefix = format!("{prose}[reply] evidence\n");
        let before = OutputSource::new(&prefix);
        assert!(before.is_control_line(prose.len(), "[reply] evidence"));
        assert_eq!(before.stable_prefix_end(false), prose.len());

        let complete = format!("{prefix}\n[reply]: /original\n");
        let after = OutputSource::new(&complete);
        assert!(!after.is_control_line(prose.len(), "[reply] evidence"));
        assert_eq!(after.stable_prefix_end(false), prose.len());
        assert_eq!(after.stable_prefix_end(true), complete.len());
        let partial_prose = "观察记录：内容仍在继续";
        assert_eq!(OutputSource::new(partial_prose).stable_prefix_end(false), partial_prose.len());
        assert_eq!(OutputSource::new("观察\ndi").stable_prefix_end(false), "观察\n".len());
        assert_eq!(OutputSource::new("观察\n [reply").stable_prefix_end(false), "观察\n".len());
        assert_eq!(OutputSource::new("观察\n  di").stable_prefix_end(false), "观察\n".len());
        assert_eq!(OutputSource::new("观察\n ").stable_prefix_end(false), "观察\n".len());
        let indented_code = "观察\n    [reply";
        assert_eq!(OutputSource::new(indented_code).stable_prefix_end(false), indented_code.len());
    }

    /// The versioned target round-trips; older shapes are only readable
    /// through the explicit legacy reader used by the Store migration.
    #[test]
    fn only_the_versioned_target_deserializes() {
        let target = PublicationTarget::new("qq", "group", "12345", "qq:9");
        let bytes = serde_json::to_string(&target).unwrap();
        assert_eq!(
            serde_json::from_str::<PublicationTarget>(&bytes).unwrap(),
            target
        );
        assert!(serde_json::from_str::<PublicationTarget>(r#"{"channel":"qq","kind":"group","id":7}"#).is_err());
        assert!(serde_json::from_str::<PublicationTarget>(r#"{"kind":"relay_room","id":7}"#).is_err());
        let legacy = PublicationTarget::read_legacy(&serde_json::json!({"channel":"qq","kind":"group","id":7}))
            .unwrap();
        assert_eq!(legacy.id, "7");
        assert!(legacy.account.is_empty());
        let pre_plugin =
            PublicationTarget::read_legacy(&serde_json::json!({"kind":"relay_room","id":7})).unwrap();
        assert_eq!(pre_plugin.channel, "relay");
        assert_eq!(pre_plugin.kind, "room");
    }

    /// The audience kind is not an account. The grant binds the account
    /// namespace and refuses to contradict its own target.
    #[test]
    fn a_grant_binds_the_account_namespace() {
        let grant = |account: Option<&str>, target_account: &str| ModelChildReplyGrant {
            target: PublicationTarget::new("qq", "group", "12345", target_account),
            account: account.map(str::to_string),
            allowed_message_types: vec!["text".into()],
            reply_to_event_id: None,
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        };
        assert_eq!(grant(None, "qq:9").account_namespace(), "qq:9");
        assert_eq!(grant(Some("qq:9"), "qq:9").account_namespace(), "qq:9");
        assert_eq!(grant(None, "").account_namespace(), "");
        assert_eq!(grant(Some("  "), "qq:9").account_namespace(), "qq:9");
        assert!(!grant(None, "qq:9").contradicts_target_account());
        assert!(!grant(Some("qq:9"), "qq:9").contradicts_target_account());
        assert!(!grant(Some("qq:9"), "").contradicts_target_account());
        assert!(grant(Some("qq:9"), "qq:10").contradicts_target_account());
    }
}

/// One tool the child may call. It names a registered native definition; the
/// runtime binds the real handler, its authority and its own execution
/// contract. An authored kind is not a capability until the registry has it.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChildTool {
    pub kind: String,
    pub definition_version: u32,
}

/// One authored context block. The child receives it with its own label, so
/// the delegator can hand over material without editing the child's prompt.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChildContext {
    pub label: String,
    pub text: String,
}

/// The child's own finite budget. It is allocated by the delegator; a nested
/// child may only receive what its parent has left.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChildBudget {
    /// Output tokens the whole run may reserve across all of its steps.
    pub max_total_tokens: u64,
    /// Model steps the run may take.
    pub max_steps: u32,
    /// Tool calls the run may make.
    pub max_tool_calls: u32,
}

/// The reply authority a delegator may hand to a model child. The runtime
/// binds it to the child's own task identity at freeze time; the channel
/// plugin interprets the target. Without such a grant the child cannot
/// publish: an ordinary child has no outbound authority.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChildReplyGrant {
    /// The resolved destination. The channel plugin owns this namespace.
    pub target: PublicationTarget,
    /// The account namespace this grant is bound to. Absent (or empty) means
    /// the target's own account is used.
    ///
    /// The audience kind (`group`, `private`, `feishu-chat`, ...) names WHICH
    /// kind of audience a platform id belongs to. It is never an account: the
    /// account names the connector instance that owns the conversation. A
    /// grant may name the account explicitly, but it may not contradict the
    /// account its own target carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// Message types the child may send on this grant.
    pub allowed_message_types: Vec<String>,
    /// The event this grant answers, when the delegator names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_to_event_id: Option<crate::ids::EntityId>,
    /// The grant stops working at this instant.
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

impl ModelChildReplyGrant {
    /// The account namespace this grant is bound to.
    ///
    /// The publication target owns the account. An explicit grant account
    /// wins when it is present and non-empty; otherwise the target's own
    /// account is used, which may be empty for an unscoped record.
    pub fn account_namespace(&self) -> &str {
        match self.account.as_deref().map(str::trim) {
            Some(account) if !account.is_empty() => account,
            _ => self.target.account.as_str(),
        }
    }

    /// True when the grant names an account the target does not.
    ///
    /// Such a grant would send to one account while claiming another, so it
    /// is refused instead of resolved by guesswork.
    pub fn contradicts_target_account(&self) -> bool {
        let explicit = self.account.as_deref().map(str::trim).unwrap_or_default();
        let target = self.target.account.trim();
        !explicit.is_empty() && !target.is_empty() && explicit != target
    }
}

impl ModelChildBudget {
    /// Default step count of a child that did not author one.
    pub const DEFAULT_MAX_STEPS: u32 = 8;

    /// The effective budget of a spec. An authored budget is used as written;
    /// otherwise the run gets the finite default derived from the child's own
    /// per-step output budget. The resolution lives here so the subject that
    /// freezes the contract and the store that admits it agree on one number.
    pub fn resolve(spec: &ModelChildSpec) -> ModelChildBudget {
        match &spec.budget {
            Some(budget) => budget.clone(),
            None => ModelChildBudget {
                max_total_tokens: spec.max_tokens.saturating_mul(u64::from(Self::DEFAULT_MAX_STEPS)),
                max_steps: Self::DEFAULT_MAX_STEPS,
                max_tool_calls: Self::DEFAULT_MAX_STEPS,
            },
        }
    }

    /// Integer limits are finite; the author chooses their magnitude. Parent
    /// allowance and actual resource admission remain separate constraints.
    pub fn is_finite(&self) -> bool {
        self.max_steps > 0 && self.max_total_tokens > 0
    }
}

/// Authored semantic task, not an endpoint, authority grant or tool schema.
/// The runtime binds the exact transport and enforces the child's own budget.
///
/// `max_tokens` is the child's per-step output budget. It is the child's own
/// number: it is not mechanically capped by the delegating step's single-turn
/// output cap. Only real transport facts and the child's own
/// budget bound it.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelChildSpec {
    pub goal: String,
    /// REQUIRED non-empty string whenever creating a new child run (when
    /// `continue_task_id` is absent). Optional ONLY when `continue_task_id` is
    /// provided: omitting it (or passing `null`) with `continue_task_id`
    /// inherits the continued run's frozen `system_prompt`, while passing a new
    /// non-empty `system_prompt` overrides it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    pub model: String,
    /// Select an exact installed provider profile from the delegating step's
    /// frozen routing facts. Absence keeps that step's original transport;
    /// a model name alone never selects another provider or account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    pub max_tokens: u64,
    /// The tools this child may call. Omitting this field on a fresh child
    /// creates a text-only child; omitting it with `continue_task_id` inherits
    /// the continued run's frozen tools, while an explicit `[]` narrows to a
    /// text-only child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ModelChildTool>>,
    /// Authored context handed to the child next to its goal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context: Vec<ModelChildContext>,
    /// The run's finite budget. Absent means the finite default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<ModelChildBudget>,
    /// The outbound authority this child may use. Absent means the child
    /// cannot publish at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_grant: Option<ModelChildReplyGrant>,
    /// Continue an earlier finite child run instead of starting a new one.
    ///
    /// The named task must be a finished model child of the same subject.
    /// Its recorded transcript is reused and its already executed tool calls
    /// are read, never run again: a continuation is the same discussion, not
    /// a second child.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_task_id: Option<crate::ids::EntityId>,
    /// The owner's answer to the question the continued child asked. It is
    /// the owner's own words, delivered as the next user turn of the same
    /// discussion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_answer: Option<String>,
    /// The name the delegator gave this child.
    /// Peers address it by this name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The team this child works in. Children the same decision started
    /// with the same team label are peers: they talk to each other directly
    /// instead of relaying through the subject.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ModelChildContinuationError {
    #[error("continue_task_id 续传需要非空 owner_answer（若任务没有提问，请重新发起 model.child 或补充续传说明）")]
    MissingAnswer,
    #[error("owner_answer 只能与 continue_task_id 一起使用")]
    MissingTask,
}

impl ModelChildSpec {
    /// 仅供新委派预检和 S1 准入使用，历史契约仍按封存时的规则解码。
    pub fn validate_continuation(&self) -> Result<(), ModelChildContinuationError> {
        self.validate_continuation_with(false)
    }

    /// 与 validate_continuation 同规则；仅当原任务终态回执明确允许无答复续跑时允许省略。
    pub fn validate_continuation_with(&self, allow_missing_answer: bool) -> Result<(), ModelChildContinuationError> {
        match (self.continue_task_id, self.owner_answer.as_deref()) {
            (Some(_), Some(answer)) if answer.trim().is_empty() => Err(ModelChildContinuationError::MissingAnswer),
            (Some(_), None) if !allow_missing_answer => {
                Err(ModelChildContinuationError::MissingAnswer)
            }
            (None, Some(_)) => Err(ModelChildContinuationError::MissingTask),
            _ => Ok(()),
        }
    }

    /// Bound for a child name or a team label.
    pub const MAX_LABEL_CHARS: usize = 64;

    /// The explicitly authored tools, or an empty slice when omitted.
    pub fn tools_slice(&self) -> &[ModelChildTool] {
        self.tools.as_deref().unwrap_or(&[])
    }

    /// The goal's first non-empty line, cut to 80 characters: how a roster
    /// or a task list names this child's work in one line.
    pub fn goal_summary(&self) -> String {
        let line = self.goal.lines().find(|line| !line.trim().is_empty()).unwrap_or("").trim();
        let mut summary: String = line.chars().take(80).collect();
        if line.chars().count() > 80 {
            summary.push('…');
        }
        summary
    }

    /// A name or team label is short, single-line text that can stand inside
    /// a `[tell:<name>]` control line: no brackets, no colon, no control
    /// characters. This is structure, not a judgement about the words.
    pub fn valid_label(label: &str) -> bool {
        let trimmed = label.trim();
        !trimmed.is_empty()
            && trimmed == label
            && label.chars().count() <= Self::MAX_LABEL_CHARS
            && !label
                .chars()
                .any(|ch| ch.is_control() || matches!(ch, '[' | ']' | ':' | '：'))
    }
}

/// Authored disposition of one durable input event. The sealed decision binds
/// it to the exact event selected into this step's S0.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DispositionSpec {
    /// 单个事件 ID（直接填本轮列表的 8 位无歧义短前缀，或完整 UUID；与 event_ids 至少传一个）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub event_id: Option<EntityId>,
    /// 批量处置的事件 ID 数组（每项直接填本轮列表的 8 位无歧义短前缀，或完整 UUID）。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schemars(with = "Vec<String>")]
    pub event_ids: Vec<EntityId>,
    /// The disposition the subject authored for this event. Only the four
    /// authored values are ever offered here; the value that exists only to
    /// read sealed history is deliberately absent from this schema, so the
    /// offered protocol language never names it.
    #[schemars(with = "AuthoredDisposition")]
    pub disposition: crate::subject::Disposition,
    /// 可选理由；非 acknowledged 留空时记为 no action needed。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<crate::subject::EventPriority>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_after: Option<chrono::DateTime<chrono::Utc>>,
}

impl DispositionSpec {
    /// All distinct target event IDs (`event_id` first, then `event_ids`).
    pub fn target_event_ids(&self) -> Vec<crate::ids::EntityId> {
        let mut ids = Vec::new();
        if let Some(id) = self.event_id {
            ids.push(id);
        }
        for id in &self.event_ids {
            if !ids.contains(id) {
                ids.push(*id);
            }
        }
        ids
    }
}

/// Compute the minimal unambiguous canonical UUID prefix (at least 8 hex chars,
/// never ending with `-`) for `event_id` within `universe`.
///
/// The returned string is always accepted by [`resolve_event_id_prefix`] against
/// the same `universe` and is an exact leading substring of `event_id.to_string()`.
pub fn minimal_event_id_prefix(event_id: EntityId, universe: &[EntityId]) -> String {
    let full = event_id.to_string();
    let mut len = 8usize;
    loop {
        if len >= full.len() {
            return full;
        }
        if full.as_bytes()[len - 1] == b'-' {
            len += 1;
            continue;
        }
        let prefix = &full[..len];
        let collides = universe
            .iter()
            .any(|other| *other != event_id && other.to_string().starts_with(prefix));
        if !collides {
            return prefix.to_owned();
        }
        len += 1;
    }
}

/// Parsed UUID input that accepts either a full canonical `EntityId` or an
/// 8–35 character hex/hyphen prefix normalized to canonical lowercase
/// hyphenated form, with an exclusive ASCII upper bound for SQLite B-tree
/// range scans (`col >= canonical AND col < upper`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntityIdRef {
    Exact(EntityId),
    Prefix {
        /// Original trimmed user/model input for diagnostics.
        raw: String,
        /// Canonical lowercase hyphenated prefix (e.g. `"d60fa98d"` or `"d60fa98d-1111"`).
        canonical: String,
        /// Exclusive ASCII upper bound such that `id >= canonical && id < upper`
        /// iff `id.starts_with(canonical)` for canonical lowercase UUID strings.
        upper: String,
    },
}

/// Parse a full UUID or an 8–35 character hex/hyphen prefix.
pub fn parse_entity_id_ref(raw: &str, label: &str) -> Result<EntityIdRef, String> {
    let trimmed = raw.trim();
    if let Ok(full) = trimmed.parse::<EntityId>() {
        return Ok(EntityIdRef::Exact(full));
    }
    let canonical = normalize_uuid_prefix(trimmed).ok_or_else(|| {
        format!("无效的 {label} {trimmed:?}：请提供完整 UUID 或 8 位以上十六进制前缀")
    })?;
    let last = canonical
        .as_bytes()
        .last()
        .copied()
        .ok_or_else(|| format!("无效的 {label} {trimmed:?}"))?;
    let mut upper = canonical[..canonical.len() - 1].to_owned();
    upper.push(char::from(last + 1));
    Ok(EntityIdRef::Prefix {
        raw: trimmed.to_owned(),
        canonical,
        upper,
    })
}

fn normalize_uuid_prefix(trimmed: &str) -> Option<String> {
    if !(8..=35).contains(&trimmed.len()) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.contains(&b'-') {
        let mut hex_count = 0usize;
        for (idx, &byte) in bytes.iter().enumerate() {
            if matches!(idx, 8 | 13 | 18 | 23) {
                if byte != b'-' {
                    return None;
                }
            } else if byte.is_ascii_hexdigit() {
                hex_count += 1;
            } else {
                return None;
            }
        }
        if hex_count < 8 {
            return None;
        }
        Some(lower)
    } else {
        if bytes.len() > 31 || !bytes.iter().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut out = String::with_capacity(bytes.len() + 4);
        for (idx, &byte) in bytes.iter().enumerate() {
            if matches!(idx, 8 | 12 | 16 | 20) {
                out.push('-');
            }
            out.push(char::from(byte));
        }
        Some(out)
    }
}

/// Format minimal distinguishing prefixes alongside canonical IDs for an
/// ambiguous short-prefix diagnostic so a caller knows how much to extend.
pub fn format_ambiguous_id_candidates(conflicts: &[EntityId]) -> Vec<String> {
    conflicts
        .iter()
        .map(|id| {
            let prefix = minimal_event_id_prefix(*id, conflicts);
            let full = id.to_string();
            if prefix == full {
                full
            } else {
                format!("{prefix} ({full})")
            }
        })
        .collect()
}

/// Resolve a full UUID or an unambiguous 8–35 character hex/hyphen prefix
/// against the visible candidate event IDs of the current step.
///
/// Full UUID strings parse directly without consulting `candidates` so later
/// checks can still distinguish unselected or already-settled durable events.
pub fn resolve_event_id_prefix(raw: &str, candidates: &[EntityId]) -> Result<EntityId, String> {
    let (trimmed, canonical) = match parse_entity_id_ref(raw, "事件 ID")? {
        EntityIdRef::Exact(full) => return Ok(full),
        EntityIdRef::Prefix { raw, canonical, .. } => (raw, canonical),
    };
    let mut matches: Vec<EntityId> = Vec::new();
    for candidate in candidates {
        if matches.contains(candidate) {
            continue;
        }
        if candidate.to_string().starts_with(&canonical) {
            matches.push(*candidate);
        }
    }
    match matches.as_slice() {
        [only] => Ok(*only),
        [] => Err(format!(
            "事件 ID 前缀 {trimmed:?} 未匹配本轮任何待处置事件（当前可选 {} 条）",
            candidates.len()
        )),
        many => {
            let conflicts = format_ambiguous_id_candidates(many);
            Err(format!(
                "事件 ID 前缀 {trimmed:?} 存在歧义，匹配到 {} 个本轮事件（{}），请提供更长前缀或完整 event_id",
                many.len(),
                conflicts.join("、")
            ))
        }
    }
}

/// Resolve an optional short `origin_event_id` prefix inside raw `obligation`
/// tool arguments using `resolve_origin`, returning canonical full UUID
/// strings while leaving all other fields untouched for typed validation.
pub fn resolve_obligation_args_with<F>(
    mut value: serde_json::Value,
    mut resolve_origin: F,
) -> Result<serde_json::Value, String>
where
    F: FnMut(&str) -> Result<EntityId, String>,
{
    let Some(obj) = value.as_object_mut() else {
        return Ok(value);
    };
    if let Some(origin) = obj.get_mut("origin_event_id")
        && let Some(raw) = origin.as_str()
    {
        let resolved = resolve_origin(raw)?;
        *origin = serde_json::Value::String(resolved.to_string());
    }
    Ok(value)
}

/// Resolve any short `event_id` / `event_ids` prefixes inside raw `dispose`
/// tool arguments against `candidates`, returning full canonical UUID strings
/// while leaving all other fields untouched for typed validation.
pub fn resolve_disposition_args(
    mut value: serde_json::Value,
    candidates: &[EntityId],
) -> Result<serde_json::Value, String> {
    let Some(obj) = value.as_object_mut() else {
        return Ok(value);
    };
    if let Some(event_id) = obj.get_mut("event_id")
        && let Some(raw) = event_id.as_str()
    {
        let resolved = resolve_event_id_prefix(raw, candidates)?;
        *event_id = serde_json::Value::String(resolved.to_string());
    }
    if let Some(event_ids) = obj.get_mut("event_ids")
        && let Some(items) = event_ids.as_array_mut()
    {
        for item in items {
            if let Some(raw) = item.as_str() {
                let resolved = resolve_event_id_prefix(raw, candidates)?;
                *item = serde_json::Value::String(resolved.to_string());
            }
        }
    }
    Ok(value)
}

/// The disposition language a model may author. `Disposition` carries one
/// more variant that exists only to read sealed history and is never
/// authored; it is absent here, so the offered schema and the decoder both
/// keep exactly these four values.
#[derive(schemars::JsonSchema, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthoredDisposition {
    Acknowledged,
    Deferred,
    Delegated,
    Ignored,
}

/// A durable obligation the subject takes on: it stays ready and is read
/// back into a later S0 until completed or explicitly cancelled.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObligationSpec {
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on_task_id: Option<EntityId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_condition: Option<String>,
    /// 来源事件 ID（8+ 位短前缀或完整 UUID）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "Option<String>")]
    pub origin_event_id: Option<EntityId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<chrono::DateTime<chrono::Utc>>,
}

/// Authored dialogue turn to a durable task (usually a model child).
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DialogueSpec {
    pub target_task_id: EntityId,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_reply_to: Option<EntityId>,
    /// Defaults to the child direction; `to_subject` is how a child answers
    /// its parent and is not authored by the subject loop.
    #[serde(default)]
    pub direction: crate::subject::DialogueDirection,
}

/// The subject's own attention decision (do-not-disturb and back). A switch
/// off requires the sources it silences and a review time; it is never an
/// unbounded silent switch.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttentionSpec {
    pub state: crate::subject::AttentionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<crate::subject::AttentionPhase>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<crate::ids::EntityId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub penetration: Option<crate::subject::AttentionPenetration>,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_after: Option<chrono::DateTime<chrono::Utc>>,
}

/// The subject's explicit cancellation of one native child task. Cancellation
/// fences new work; it does not erase started effects or their receipts.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskCancelSpec {
    pub task_id: crate::ids::EntityId,
    pub reason: String,
}

/// The subject's adoption of one live steer that was carried into this
/// step's sealed request. The submission key must name a steer that was
/// actually selected into this S0; the store re-checks that binding at S1.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SteerSpec {
    pub submission_id: String,
}

/// The subject's explicit decision about one reconciliation case: the
/// external effect stays unknown, and the subject records why it can keep
/// working with that residue. It never claims the effect did not happen
/// (X11), so there is no "resolved" authored here.
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReconcileSpec {
    /// A case that was actually carried into this step's S0.
    pub case_id: EntityId,
    /// The evidence this reading rests on — receipt identities already
    /// attached to that case. A reason that cites a receipt it never saw is
    /// refused at S1 (reasons terminate at an observation,
    /// original or receipt).
    pub reason_refs: Vec<EntityId>,
    /// What uncertainty remains, and what evidence would still settle it.
    pub remaining_impact: String,
}

/// 这项约定只管主体自己向一个会话发言。来源由封存输入的信封绑定。
#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ParticipationSpec {
    /// 作出这项判断所依据的入站消息 event_id。listen 可援引已经呈现过的历史消息，speak 依据本轮的新消息。
    pub event_id: EntityId,
    pub state: ParticipationState,
    pub reason: String,
}

#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParticipationState { Listen, Speak }

impl ParticipationSpec {
    pub fn target(&self, event: &crate::inbox::InboxEvent) -> Option<PublicationTarget> {
        if event.event_id != self.event_id || event.kind != crate::inbox::InboxEventKind::Message { return None; }
        let envelope = crate::channel::ChannelEnvelope::deserialize(&event.payload).ok()?;
        let endpoint = envelope.reply_target?;
        if envelope.schema_version != 1 || envelope.actor.own_account == Some(true) || envelope.message_id.is_empty() || endpoint.account.is_empty()
            || envelope.account != endpoint.account || envelope.tenant != endpoint.tenant
            || envelope.conversation != endpoint.conversation || endpoint.id.is_empty() || endpoint.kind.is_empty() { return None; }
        Some(PublicationTarget::new(envelope.provider, endpoint.kind, endpoint.id, endpoint.account)
            .with_scope(endpoint.tenant, endpoint.conversation))
    }
}

/// One policy request the subject makes of its own runtime.
///
/// The kinds here are the ones no dispatcher serves yet: the request is
/// recorded as an unbound capability gap, never as a refusal, and the subject
/// can see it in its next step (G57).
#[derive(schemars::JsonSchema, Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PolicySpec {
    /// Which policy the subject is asking about.
    pub kind: PolicyRequestKind,
    /// What it wants, in its own words.
    pub description: String,
    /// Optional compare-and-apply revision for automatic KV preferences.
    #[serde(default)]
    pub target_revision: Option<u64>,
    /// Typed preferences for `resource_share`; prose is never parsed into
    /// executable policy values.
    #[serde(default)]
    pub resource_share: Option<crate::subject::ResourceShareChange>,
}

/// The policy requests a subject may make.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyRequestKind {
    /// How the subject's own compute is shared between its work and its
    /// children.
    ResourceShare,
    /// Whether and what the subject updates on its own.
    UpdatePolicy,
    /// Whether and how the subject reaches the network.
    NetworkPolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutputAction {
    /// 该调用在取得执行权之前被拒绝，按原 ID 向下一轮交付原因。
    ToolError { reason: String },
    Reply {
        target: PublicationTarget,
        text: String,
    },
    /// 一次渠道管理操作：插件对目标会话调用平台管理端点。它改变群状态
    /// 或读取平台数据，不产生消息和附件。
    ChannelOp {
        target: PublicationTarget,
        operation: String,
        params: serde_json::Value,
    },
    Remember {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        supersedes_entry_id: Option<crate::ids::EntityId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        knowledge_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        applicability: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<String>,
        /// The memory page this goes on; absent means the page of that day.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        page: Option<String>,
    },
    Delegate {
        text: String,
        /// Explicit child definition; no shell/SSH authority is exposed to the subject.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        definition: Option<crate::task::NativeTaskDefinition>,
    },
    DelegateModel {
        /// The child's authored contract. It is boxed so one large variant
        /// does not inflate every parsed output; the serialized shape is the
        /// same object, so a stored or replayed output keeps its bytes.
        spec: Box<ModelChildSpec>,
    },
    Identity {
        change: IdentityChange,
    },
    /// Read-only inspection of the current identity snapshot (and optional
    /// revision history with factual provenance).
    IdentityInspect {
        #[serde(default)]
        include_history: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<usize>,
    },
    /// Restore `name`/`soul`/`personality` to a prior revision as a new
    /// monotonic revision (preserving immutable history per K3).
    IdentityRestore {
        target_revision: u64,
    },
    /// The subject's own semantic wait decision. One wait control per result.
    SemanticWait {
        change: crate::subject::SemanticWaitChange,
        /// The subject chose to be quiet until something happens. Without it
        /// the subject keeps thinking while the wait is open.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        quiet: bool,
    },
    /// Authored disposition of one selected input event.
    Dispose {
        spec: DispositionSpec,
    },
    /// A durable obligation taken on by this step.
    Obligation {
        spec: ObligationSpec,
    },
    /// Complete or cancel an existing obligation sealed into this step.
    ObligationTerminal {
        change: crate::subject::ObligationTerminalChange,
    },
    /// An authored dialogue turn to a durable task.
    Dialogue {
        spec: DialogueSpec,
    },
    Participation {
        spec: ParticipationSpec,
        /// 首版 schema 6 仅在对应的 policy intent 保存目标。
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<PublicationTarget>,
    },
    /// Attention switch (do-not-disturb / resume).
    Dnd {
        spec: AttentionSpec,
    },
    /// Cancel one native child task through the installed native runtime.
    TaskCancel {
        spec: TaskCancelSpec,
    },
    /// The subject adopted one live steer carried into this step.
    Steer {
        spec: SteerSpec,
    },
    /// The subject asks for a policy of its own: how compute is shared, or
    /// how updates and networking behave. The request is durable; whether an
    /// installation can serve it is a fact it can see.
    Policy {
        spec: PolicySpec,
    },
    /// The subject accepted one unknown external effect for now.
    Reconcile {
        spec: ReconcileSpec,
    },
}

/// One structured tool call emitted by a provider (blocking or streamed).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

impl ProviderToolCall {
    /// 同一供应商可在不同请求中复用 ID。账本身份绑定请求与原始 ID。
    pub fn action_id(&self, request_id: EntityId) -> EntityId {
        let mut key = request_id.0.as_bytes().to_vec();
        key.extend_from_slice(self.id.as_bytes());
        EntityId::derived("shenko.provider-tool-call.v1", &key)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutputControl {
    pub action_id: EntityId,
    pub spans: Vec<OutputSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call: Option<ProviderToolCall>,
    pub action: OutputAction,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedOutput {
    /// 本次可见正文所属的网页输入。工具后继步骤沿用发起请求的输入身份。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub direct_input_ids: Vec<EntityId>,
    pub schema_version: u32,
    pub step_id: EntityId,
    pub raw_ref: ObjectRef,
    /// Natural-language text, with active control syntax removed. No rewriting.
    pub text: String,
    pub controls: Vec<OutputControl>,
}

#[cfg(test)]
mod disposition_prefix_tests {
    use super::{resolve_disposition_args, resolve_event_id_prefix};
    use crate::ids::EntityId;

    #[test]
    fn dispose_short_prefix_resolution_covers_full_unique_ambiguous_missing_and_mixed_batch() {
        let a: EntityId = "d60fa98d-1111-4111-8111-111111111111".parse().unwrap();
        let b: EntityId = "d60fa98d-2222-4222-8222-222222222222".parse().unwrap();
        let c: EntityId = "a1b2c3d4-3333-4333-8333-333333333333".parse().unwrap();
        let outside: EntityId = "ffffffff-4444-4444-8444-444444444444".parse().unwrap();
        let candidates = [a, b, c];

        // Full UUID always parses directly (even outside candidates).
        assert_eq!(resolve_event_id_prefix(&outside.to_string(), &candidates).unwrap(), outside);
        // 8-char unique prefix (lower and upper) resolves to full EntityId.
        assert_eq!(resolve_event_id_prefix("a1b2c3d4", &candidates).unwrap(), c);
        assert_eq!(resolve_event_id_prefix("A1B2C3D4", &candidates).unwrap(), c);
        // Longer hyphenated prefix disambiguates otherwise colliding 8-char prefixes.
        assert_eq!(resolve_event_id_prefix("d60fa98d-1111", &candidates).unwrap(), a);
        assert_eq!(resolve_event_id_prefix("d60fa98d-2222", &candidates).unwrap(), b);
        // Ambiguous 8-char prefix returns clear rejection listing conflicts.
        let ambiguous = resolve_event_id_prefix("d60fa98d", &candidates).unwrap_err();
        assert!(ambiguous.contains("歧义") && ambiguous.contains(&a.to_string()) && ambiguous.contains(&b.to_string()), "{ambiguous}");
        // Non-existent 8-char prefix fails clearly.
        let missing = resolve_event_id_prefix("deadbeef", &candidates).unwrap_err();
        assert!(missing.contains("未匹配"), "{missing}");
        // Too short (<8) or non-hex fails clearly.
        assert!(resolve_event_id_prefix("a1b2c3d", &candidates).is_err());
        assert!(resolve_event_id_prefix("not-a-hex-id", &candidates).is_err());

        // Mixed event_ids array (short prefix + full UUID) resolves both to canonical UUIDs.
        let resolved = resolve_disposition_args(
            serde_json::json!({
                "event_ids": ["a1b2c3d4", a.to_string()],
                "disposition": "acknowledged",
            }),
            &candidates,
        )
        .unwrap();
        assert_eq!(resolved["event_ids"], serde_json::json!([c.to_string(), a.to_string()]));
    }

    #[test]
    fn minimal_event_id_prefix_defaults_to_8_expands_collisions_and_roundtrips() {
        let unique: EntityId = "a1b2c3d4-3333-4333-8333-333333333333".parse().unwrap();
        let collide_a: EntityId = "d60fa98d-1111-4111-8111-111111111111".parse().unwrap();
        let collide_b: EntityId = "d60fa98d-1122-4111-8111-111111111112".parse().unwrap();
        let tail_a: EntityId = "eeeeeeee-aaaa-4aaa-8aaa-aaaaaaaaaaa1".parse().unwrap();
        let tail_b: EntityId = "eeeeeeee-aaaa-4aaa-8aaa-aaaaaaaaaaa2".parse().unwrap();
        let universe = [unique, collide_a, collide_b, tail_a, tail_b];

        assert_eq!(super::minimal_event_id_prefix(unique, &universe), "a1b2c3d4");
        assert_eq!(super::minimal_event_id_prefix(collide_a, &universe), "d60fa98d-111");
        assert_eq!(super::minimal_event_id_prefix(collide_b, &universe), "d60fa98d-112");
        assert_eq!(super::minimal_event_id_prefix(tail_a, &universe), tail_a.to_string());
        assert_eq!(super::minimal_event_id_prefix(tail_b, &universe), tail_b.to_string());

        for id in universe {
            let prefix = super::minimal_event_id_prefix(id, &universe);
            assert!(!prefix.ends_with('-'), "prefix must not end with hyphen: {prefix}");
            assert_eq!(resolve_event_id_prefix(&prefix, &universe).unwrap(), id);
        }
    }

    #[test]
    fn entity_id_ref_and_native_turn_end_extraction() {
        use super::{EntityIdRef, extract_native_visible_text, parse_entity_id_ref};

        let full: EntityId = "d60fa98d-1111-4111-8111-111111111111".parse().unwrap();
        assert_eq!(
            parse_entity_id_ref(&full.to_string(), "task_id").unwrap(),
            EntityIdRef::Exact(full)
        );
        let p8 = parse_entity_id_ref("D60FA98D", "task_id").unwrap();
        assert_eq!(
            p8,
            EntityIdRef::Prefix {
                raw: "D60FA98D".into(),
                canonical: "d60fa98d".into(),
                upper: "d60fa98e".into(),
            }
        );
        // Hyphenless 12-char hex normalizes to canonical hyphenated range.
        let p12 = parse_entity_id_ref("d60fa98d1111", "task_id").unwrap();
        assert_eq!(
            p12,
            EntityIdRef::Prefix {
                raw: "d60fa98d1111".into(),
                canonical: "d60fa98d-1111".into(),
                upper: "d60fa98d-1112".into(),
            }
        );
        let full_str = full.to_string();
        if let EntityIdRef::Prefix { canonical, upper, .. } = p12 {
            assert!(full_str.as_str() >= canonical.as_str() && full_str.as_str() < upper.as_str());
        }
        assert!(parse_entity_id_ref("d60fa98", "task_id").is_err());
        assert!(parse_entity_id_ref("d60f-a98d", "task_id").is_err());
        assert!(parse_entity_id_ref("--------", "task_id").is_err());

        // Native visible text stripping when require_end=false.
        assert_eq!(
            extract_native_visible_text("结论已写完。\n\n[end]", false, false).unwrap(),
            "结论已写完。\n\n"
        );
        assert_eq!(
            extract_native_visible_text("结论已写完。\r\n  [end]   \r\n", false, false).unwrap(),
            "结论已写完。\r\n"
        );
        assert_eq!(
            extract_native_visible_text("[end]\n开头正文", false, false).unwrap(),
            "开头正文"
        );
        assert_eq!(
            extract_native_visible_text("[end]  开头正文\n\n[end]", false, false).unwrap(),
            "开头正文\n\n"
        );
        assert_eq!(
            extract_native_visible_text("  [end]\t制表符开头", false, false).unwrap(),
            "制表符开头"
        );
        // Prose mentions and Markdown literal blocks stay intact.
        for literal in [
            "代码里的 [end] 标记不要删",
            "[end] 是用来结束本轮的标记",
            "```text\n[end]\n[end]  示例\n```\n正文",
            "    [end]\n",
            "\t[end]\n",
            "> 引用\n[end]\n",
            "[end]  链接\n\n[end]: /spec\n",
        ] {
            assert_eq!(
                extract_native_visible_text(literal, false, false).unwrap(),
                literal,
                "literal prose/code must not be stripped: {literal:?}"
            );
        }
        // require_end=true keeps strict truncation and post-[end] refusal.
        assert_eq!(
            extract_native_visible_text("[end]  开头正文\n[end]\n", false, true).unwrap(),
            "开头正文\n"
        );
        let incomplete = extract_native_visible_text("[end]  未写完的正文", false, true).unwrap_err();
        assert!(matches!(incomplete, crate::error::ShenkoError::Protocol(p) if p.code == "MODEL_RESULT_INCOMPLETE"));
        let post_end = extract_native_visible_text("[end]\ninvalid continuation", false, true).unwrap_err();
        assert!(matches!(post_end, crate::error::ShenkoError::Protocol(p) if p.code == "CONTROL_PROTOCOL_INVALID"));
    }
}
