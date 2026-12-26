//! 文字每种墨色分配 12 级覆盖度，实线只占 2 项，另留 125 项给缩略图。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
#[repr(u8)]
pub(crate) enum Ink {
    #[default]
    Text,
    Strong,
    Quote,
    Code,
    User,
    Assistant,
    Tool,
    Meta,
    Heading,
}

const WARM: [u8; 3] = [141, 47, 7];
const COLORS: [[u8; 3]; 9] = [
    [14, 23, 35],
    WARM,
    [92, 48, 132],
    [0, 68, 66],
    [0, 67, 149],
    [79, 44, 146],
    [11, 83, 115],
    [64, 77, 97],
    WARM,
];
const LEVELS: u8 = 12;
pub(super) const BORDER: u8 = COLORS.len() as u8 * LEVELS;
pub(super) const RULE: u8 = BORDER + 1;
pub(super) const PHOTO: u8 = RULE + 1;

impl Ink {
    pub(super) fn index(self, coverage: u8) -> u8 {
        self as u8 * LEVELS + ((u16::from(coverage) * 11 + 127) / 255) as u8
    }
}

pub(super) fn palette() -> Vec<u8> {
    let mut rgb = Vec::with_capacity(256 * 3);
    for (i, color) in COLORS.iter().enumerate() {
        let background = if i == Ink::Code as usize {
            [235; 3]
        } else if i == Ink::Strong as usize {
            [255, 232, 177]
        } else {
            [255; 3]
        };
        for level in 0..u16::from(LEVELS) {
            for (&channel, base) in color.iter().zip(background) {
                rgb.push(((u16::from(channel) * level + base * (11 - level)) / 11) as u8);
            }
        }
    }
    rgb.extend_from_slice(&[81, 131, 149]);
    rgb.extend_from_slice(&[204, 216, 232]);
    for i in 0..125u16 {
        for channel in [i / 25, i / 5 % 5, i % 5] {
            rgb.push((channel * 255 / 4) as u8);
        }
    }
    rgb
}

/// 只识别同一行内完整、可见的简单强调。向前最多看 256 个字符，不复制原文。
/// 返回含两端标记的字符数。缺字会展开为转义串，因此不跨越缺字匹配。
fn emphasis_len(rest: &str, limit: usize, marker: char, width: usize) -> Option<usize> {
    let delimiter = &rest[..width];
    let body = &rest[width..];
    let mut space = true;
    for (n, (offset, c)) in body
        .char_indices()
        .take(limit.min(256).saturating_sub(2 * width - 1))
        .enumerate()
    {
        if c == marker {
            let after = body[offset..].strip_prefix(delimiter)?;
            return (!space
                && !after.starts_with(marker)
                && !(marker == '_' && after.starts_with(|c: char| c.is_ascii_alphanumeric())))
            .then_some(n + 2 * width);
        }
        if c.is_control() || matches!(c, '`' | '\\') || !super::has_glyph(c) {
            return None;
        }
        space = c.is_whitespace();
        if n == 0 && space {
            return None;
        }
    }
    None
}

/// 每条事件独立排版。已配对的双星号用等宽空白占位，内容用深暖色表达。
#[derive(Default)]
pub(crate) struct Syntax {
    line: Option<Ink>,
    fence: Option<char>,
    inline: bool,
    previous: char,
    remaining: usize,
    emphasis: Ink,
    hide_stars: bool,
}

impl Syntax {
    pub(crate) fn next(&mut self, rest: &str, c: char, limit: usize) -> (char, Ink) {
        let previous = std::mem::replace(&mut self.previous, c);
        if c == '\n' {
            self.line = None;
            self.inline = false;
            self.remaining = 0;
            return (c, Ink::Text);
        }
        if self.line.is_none() && c != ' ' {
            self.line = Some(
                if (rest.starts_with("```") || rest.starts_with("~~~"))
                    && self.fence.is_none_or(|ch| ch == c)
                {
                    self.fence = if self.fence.is_none() { Some(c) } else { None };
                    Ink::Code
                } else if self.fence.is_some() {
                    Ink::Code
                } else if c == '#' {
                    Ink::Heading
                } else if c == '>' {
                    Ink::Quote
                } else {
                    Ink::Text
                },
            );
        }
        if self.line == Some(Ink::Code) || self.fence.is_some() {
            return (c, Ink::Code);
        }
        if c == '`' {
            self.inline = !self.inline;
            return (c, Ink::Code);
        }
        if self.inline {
            return (c, Ink::Code);
        }
        if self.remaining == 0
            && matches!(c, '*' | '_')
            && previous != c
            && previous != '\\'
            && !previous.is_ascii_alphanumeric()
        {
            let double = rest.starts_with("**") || rest.starts_with("__");
            if let Some(len) = emphasis_len(rest, limit, c, if double { 2 } else { 1 }) {
                self.remaining = len;
                self.emphasis = if double { Ink::Strong } else { Ink::Quote };
                self.hide_stars = double && c == '*';
            }
        }
        if self.remaining > 0 {
            self.remaining -= 1;
            if self.hide_stars && c == '*' {
                return (' ', Ink::Text);
            }
            return (c, self.emphasis);
        }
        (c, self.line.unwrap_or_default())
    }
}
