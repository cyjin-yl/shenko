//! Project formatted spans onto channels that send a single plain text item.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};

pub(crate) fn plain_body(source: &str) -> Cow<'_, str> {
    let mut events = Parser::new_ext(source, Options::ENABLE_STRIKETHROUGH).into_offset_iter();
    let mut out = String::new();
    let mut copied = 0;
    while let Some((event, range)) = events.next() {
        match event {
            Event::Code(code) => {
                out.push_str(&source[copied..range.start]);
                out.push_str(&code);
            }
            Event::Start(
                tag @ (Tag::Heading { .. }
                | Tag::BlockQuote(_)
                | Tag::List(_)
                | Tag::CodeBlock(CodeBlockKind::Fenced(_))
                | Tag::Emphasis
                | Tag::Strong
                | Tag::Strikethrough
                | Tag::Link { .. }
                | Tag::Image { .. }),
            ) => {
                out.push_str(&source[copied..range.start]);
                render_span(source, tag, range.clone(), &mut events, &mut out);
            }
            _ => continue,
        }
        copied = range.end;
    }
    if copied == 0 {
        return Cow::Borrowed(source);
    }
    out.push_str(&source[copied..]);
    Cow::Owned(out)
}

// The parser reports whole subtrees for Start/End, and source spans for text.
// Keep the line endings between visible pieces, including blank lines in a list.
fn line_endings(source: &str, out: &mut String) {
    for (pos, _) in source.match_indices('\n') {
        if source[..pos].ends_with('\r') {
            out.push('\r');
        }
        out.push('\n');
    }
}

fn render_span<'a>(
    source: &'a str,
    root: Tag<'a>,
    range: Range<usize>,
    events: &mut impl Iterator<Item = (Event<'a>, Range<usize>)>,
    out: &mut String,
) {
    let mut consumed = range.start;
    let mut depth = 0;
    let mut links = Vec::new();
    let mut lists = Vec::new();
    let mut next = Some((Event::Start(root), range.clone()));
    while let Some((event, span)) = next {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => {
                line_endings(&source[consumed..span.start], out);
                render_fence(source, span.clone(), events, out);
                consumed = span.end;
            }
            Event::Start(tag) => {
                depth += 1;
                match tag {
                    Tag::List(first) => lists.push(first),
                    Tag::Item => {
                        line_endings(&source[consumed..span.start], out);
                        consumed = span.start;
                        for _ in 1..lists.len() {
                            out.push_str("  ");
                        }
                        if let Some(Some(number)) = lists.last_mut() {
                            // Formatting an integer into a String is infallible.
                            let _ = write!(out, "{number}. ");
                            *number += 1;
                        } else {
                            out.push_str("· ");
                        }
                    }
                    Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. } => {
                        line_endings(&source[consumed..span.start], out);
                        consumed = span.start;
                        links.push((out.len(), dest_url));
                    }
                    _ => {}
                }
            }
            Event::End(tag) => {
                depth -= 1;
                match tag {
                    TagEnd::Link | TagEnd::Image => {
                        if let Some((start, url)) = links.pop()
                            && !url.is_empty()
                            && out[start..] != *url
                        {
                            if out.len() == start {
                                out.push_str(&url);
                            } else {
                                out.push_str(" (");
                                out.push_str(&url);
                                out.push(')');
                            }
                        }
                    }
                    TagEnd::List(_) => {
                        lists.pop();
                    }
                    TagEnd::Heading(_) => {
                        // A Setext underline and its text form one heading.
                        let raw = &source[span.clone()];
                        if raw.ends_with("\r\n") {
                            out.push_str("\r\n");
                        } else if raw.ends_with('\n') {
                            out.push('\n');
                        }
                        consumed = span.end;
                    }
                    _ => {}
                }
            }
            Event::Text(text) | Event::Code(text) | Event::Html(text) | Event::InlineHtml(text) => {
                line_endings(&source[consumed..span.start], out);
                out.push_str(&text);
                consumed = span.end;
            }
            Event::SoftBreak | Event::HardBreak => {
                line_endings(&source[consumed..span.end], out);
                consumed = span.end;
            }
            Event::Rule => {
                line_endings(&source[consumed..span.start], out);
                out.push_str(&source[span.clone()]);
                consumed = span.end;
            }
            _ => {}
        }
        if depth == 0 {
            break;
        }
        next = events.next();
    }
    line_endings(&source[consumed..range.end], out);
}

fn render_fence<'a>(
    source: &str,
    range: Range<usize>,
    events: &mut impl Iterator<Item = (Event<'a>, Range<usize>)>,
    out: &mut String,
) {
    let start = out.len();
    let mut consumed = range.start;
    for (event, span) in events.by_ref() {
        match event {
            Event::Text(text) => {
                // CommonMark emits LF and leaves the CR just outside the span.
                if text.starts_with('\n') && source[consumed..span.start].ends_with('\r') {
                    out.push('\r');
                }
                out.push_str(&text);
                consumed = span.end;
            }
            Event::End(TagEnd::CodeBlock) => break,
            _ => {}
        }
    }
    // A closing fence has its own line ending outside the parser's span.
    // Remove only the separator before that fence, keeping interior blank lines.
    if source[consumed..range.end].contains(['`', '~']) && out[start..].ends_with('\n') {
        out.pop();
        if out[start..].ends_with('\r') {
            out.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_prose_keeps_its_original_bytes() {
        for body in [
            "",
            "\r\n\r\n",
            "  snake_case and other_name  \r\n\r\n",
            "2*3 and x_y\n",
            "[quote:post_123] @some_name",
        ] {
            assert!(matches!(plain_body(body), Cow::Borrowed(original) if original == body));
        }
    }

    #[test]
    fn projects_only_formatted_spans_and_keeps_literal_code_and_link_targets() {
        let body = "\r\n# 标题 ###\r\n\r\n**结论**: snake_case / `**a_b**`\r\n[**文档**](https://example.com/a_(b)) <https://example.com>\r\n\r\n";
        assert_eq!(
            plain_body(body),
            "\r\n标题\r\n\r\n结论: snake_case / **a_b**\r\n文档 (https://example.com/a_(b)) https://example.com\r\n\r\n"
        );
    }

    #[test]
    fn fences_preserve_the_literal_body_and_respect_the_closing_delimiter() {
        assert_eq!(
            plain_body("前\r\n````rs\r\n  **a_b**\r\n```\r\n\r\n````\r\n后\r\n"),
            "前\r\n  **a_b**\r\n```\r\n\r\n后\r\n"
        );
        assert_eq!(plain_body("~~~rs\nlet x_y = 2*3;\n"), "let x_y = 2*3;\n");
        assert_eq!(plain_body("```\ncode\n```"), "code");
    }

    #[test]
    fn renders_nested_styles_quotes_and_lists_in_order() {
        let text = "标题\n====\n> ***注意***\n> 下一行\n\n- *一*\n- 二\n\n3. 三\n4. 四\n";
        assert_eq!(
            plain_body(text),
            "标题\n注意\n下一行\n\n· 一\n· 二\n\n3. 三\n4. 四\n"
        );
    }
}
