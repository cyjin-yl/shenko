//! 每种墨色分配 12 级覆盖度，其余 125 个索引留给缩略图。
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
    Border,
    Rule,
}

const COLORS: [[u8; 3]; 10] = [
    [14, 23, 35],
    [141, 47, 7],
    [92, 48, 132],
    [0, 68, 66],
    [0, 67, 149],
    [79, 44, 146],
    [11, 83, 115],
    [64, 77, 97],
    [81, 131, 149],
    [204, 216, 232],
];
const LEVELS: u8 = 12;
pub(super) const PHOTO: u8 = COLORS.len() as u8 * LEVELS;

impl Ink {
    pub(super) fn index(self, coverage: u8) -> u8 {
        self as u8 * LEVELS + ((u16::from(coverage) * 11 + 127) / 255) as u8
    }
}

pub(super) fn palette() -> Vec<u8> {
    let mut rgb = Vec::with_capacity(256 * 3);
    for (i, color) in COLORS.iter().enumerate() {
        let background = if i == Ink::Code as usize { 235 } else { 255 };
        for level in 0..u16::from(LEVELS) {
            for &channel in color {
                rgb.push(((u16::from(channel) * level + background * (11 - level)) / 11) as u8);
            }
        }
    }
    for i in 0..125u16 {
        for channel in [i / 25, i / 5 % 5, i % 5] {
            rgb.push((channel * 255 / 4) as u8);
        }
    }
    rgb
}

/// 只查看当前位置和短前缀，保留所有标记和原始顺序。状态在每条事件开始时重置。
#[derive(Default)]
pub(crate) struct Syntax {
    line: Option<Ink>,
    fence: Option<char>,
    inline: bool,
    emphasis: Option<(char, Ink)>,
    remaining: usize,
    marker: Ink,
    word: bool,
}

impl Syntax {
    pub(crate) fn next(&mut self, rest: &str, c: char) -> Ink {
        let in_word = self.word;
        self.word = c.is_ascii_alphanumeric();
        if c == '\n' {
            self.line = None;
            self.inline = false;
            self.emphasis = None;
            return Ink::Text;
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
                    Ink::Strong
                } else if c == '>' {
                    Ink::Quote
                } else {
                    Ink::Text
                },
            );
        }
        if self.line == Some(Ink::Code) || self.fence.is_some() {
            return Ink::Code;
        }
        if self.remaining != 0 {
            self.remaining -= 1;
            return self.marker;
        }
        if c == '`' {
            self.inline = !self.inline;
            return Ink::Code;
        }
        if self.inline {
            return Ink::Code;
        }
        if c == '*' || (c == '_' && (!in_word || self.emphasis.is_some_and(|e| e.0 == '_'))) {
            let ink = if rest.starts_with("**") || rest.starts_with("__") {
                self.remaining = 1;
                Ink::Strong
            } else {
                Ink::Quote
            };
            self.marker = ink;
            self.emphasis = if self.emphasis == Some((c, ink)) {
                None
            } else {
                Some((c, ink))
            };
            return ink;
        }
        self.emphasis
            .map(|(_, ink)| ink)
            .or(self.line)
            .unwrap_or_default()
    }
}
