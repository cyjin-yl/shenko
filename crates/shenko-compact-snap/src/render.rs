//! 先逐行计费，所有区间通过后才复用单页的 8 位索引缓冲。
mod font;
mod style;
#[cfg(test)]
mod tests;
mod thumbnail;

use crate::SnapConfig;
use shenko_context_policy::HistoryImage;
pub(crate) use style::{Ink, Syntax};

const MAX_PAGE_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(crate) enum LayoutError {
    PageTooLarge,
    Encoding,
    OverBudget(u32),
}

const MISSING: unifont::Glyph = unifont::Glyph::Halfwidth([
    0xFF, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0x81, 0xFF,
]);

pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

pub struct Rendered {
    pub pngs: Vec<Frame>,
    pub unrenderable: u64,
}

pub fn has_glyph(c: char) -> bool {
    unifont::get_glyph(c).is_some()
}

/// Explicit ASCII marker for one character the frame font has no glyph for.
///
/// The marker always renders, so a record keeps its shape and its reading
/// order: an emoji becomes a readable `[U+1F449]` instead of a silent box,
/// and nothing claims the glyph itself was shown. Pure ASCII, so Unifont
/// draws every character of it.
pub fn escape(c: char) -> String {
    format!("[U+{:04X}]", c as u32)
}

/// Whether the bytes really are a PNG image.
///
/// A frame that is not a PNG is not a frame: the strategy refuses it instead
/// of shipping a text fallback that claims to be image proof.
pub fn is_png(bytes: &[u8]) -> bool {
    bytes.len() > 8 && bytes[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]
}

/// Wrap `text` at `columns` halfwidth cells and paginate into frames of
/// `rows` text rows. A fullwidth glyph never straddles a line end.
/// An oversized page refuses the entire input without returning partial frames.
pub fn render(text: &str, columns: u32, rows: u32) -> Rendered {
    let config = SnapConfig {
        columns,
        rows_per_frame: rows,
        ..SnapConfig::default()
    };
    let failed = || Rendered {
        pngs: Vec::new(),
        unrenderable: text.chars().count() as u64,
    };
    let Some(mut count) = Grid::count(&config, 1, u32::MAX) else {
        return failed();
    };
    if count.extend(text).is_err() {
        return failed();
    }
    let mut painter = Painter::new(&config);
    let Some(mut grid) = Grid::paint(&config, &mut painter) else {
        return failed();
    };
    if grid.extend(text).is_err() {
        return failed();
    }
    grid.finish().unwrap_or_else(|_| failed())
}

pub(crate) struct Painter {
    pixels: Vec<u8>,
    external: Option<Vec<u8>>,
}

impl Painter {
    pub(crate) fn new(config: &SnapConfig) -> Self {
        Self {
            pixels: Vec::new(),
            external: font::external(config.font_path.as_deref()),
        }
    }
}

pub(crate) struct Grid<'a> {
    columns: u32,
    rows: u32,
    width: u32,
    cell: u32,
    height: u32,
    patch: u32,
    room: u32,
    used: u32,
    lines: u32,
    pub frames: u32,
    pub tokens: u32,
    pixels: Option<&'a mut Vec<u8>>,
    fonts: Option<font::Fonts<'a>>,
    last: Ink,
    output: Rendered,
}

impl<'a> Grid<'a> {
    pub(crate) fn count(config: &SnapConfig, patch: u32, room: u32) -> Option<Self> {
        let columns = config.columns;
        let rows = config.rows_per_frame;
        if columns < 2 || rows == 0 || patch == 0 || !(10..=12).contains(&config.font_px) {
            return None;
        }
        let cell = config.font_px.div_ceil(2);
        Some(Self {
            columns,
            rows,
            width: columns.checked_mul(cell)?,
            cell,
            height: config.font_px + 2,
            patch,
            room,
            used: 0,
            lines: 0,
            frames: 0,
            tokens: 0,
            last: Ink::Text,
            pixels: None,
            fonts: None,
            output: Rendered {
                pngs: Vec::new(),
                unrenderable: 0,
            },
        })
    }

    pub(crate) fn paint(config: &SnapConfig, painter: &'a mut Painter) -> Option<Self> {
        let mut grid = Self::count(config, 1, u32::MAX)?;
        painter.pixels.clear();
        grid.pixels = Some(&mut painter.pixels);
        grid.fonts = Some(font::Fonts::new(painter.external.as_deref()));
        Some(grid)
    }

    pub(crate) fn extend(&mut self, text: &str) -> Result<(), LayoutError> {
        let mut syntax = Syntax::default();
        for (i, c) in text.char_indices() {
            let (glyph, ink) = syntax.next(&text[i..], c, usize::MAX);
            self.push(glyph, ink)?;
        }
        Ok(())
    }

    pub(crate) fn label(&mut self, text: &str, ink: Ink) -> Result<(), LayoutError> {
        for (i, c) in text.chars().enumerate() {
            self.push(c, ink)?;
            if i == 0
                && let Some(pixels) = &mut self.pixels
            {
                let start = ((self.lines - 1) * self.height * self.width) as usize;
                pixels[start..start + self.width as usize].fill(style::RULE);
            }
        }
        Ok(())
    }

    fn add_rows(&mut self, rows: u32) -> Result<(), LayoutError> {
        if rows > self.rows - self.lines {
            self.end_page()?;
        }
        let new_lines = self.lines + rows;
        let page_pixels = u64::from(self.width) * u64::from(new_lines) * u64::from(self.height);
        if page_pixels > MAX_PAGE_PIXELS {
            return Err(LayoutError::PageTooLarge);
        }
        if self.lines == 0 {
            self.frames += 1;
        }
        if let Some(pixels) = &mut self.pixels {
            // Vec 默认倍增可能越过独立像素上限。只增长到本页实际需要的大小。
            if pixels.capacity() < page_pixels as usize {
                let target = page_pixels.next_power_of_two().min(MAX_PAGE_PIXELS) as usize;
                pixels.reserve_exact(target - pixels.len());
            }
            pixels.resize(page_pixels as usize, 0);
        } else {
            let across = self.width.div_ceil(self.patch);
            let before = (self.lines * self.height).div_ceil(self.patch);
            let after = (new_lines * self.height).div_ceil(self.patch);
            let charge = u64::from(self.tokens) + u64::from(across) * u64::from(after - before);
            if charge > u64::from(self.room) {
                return Err(LayoutError::OverBudget(
                    u32::try_from(charge).unwrap_or(u32::MAX),
                ));
            }
            self.tokens = charge as u32;
        }
        self.lines = new_lines;
        self.used = 0;
        Ok(())
    }

    pub(crate) fn push(&mut self, c: char, ink: Ink) -> Result<(), LayoutError> {
        if c == '\n' {
            self.used = 0;
            return Ok(());
        }
        let glyph = unifont::get_glyph(c).unwrap_or_else(|| {
            self.output.unrenderable += 1;
            &MISSING
        });
        let cells = glyph.get_width() as u32 / 8;
        if self.used == 0 || self.used + cells > self.columns {
            self.add_rows(1)?;
        }
        self.paint_cell(c, glyph, ink, self.lines - 1);
        self.last = ink;
        self.used += cells;
        Ok(())
    }

    fn paint_cell(&mut self, c: char, glyph: &unifont::Glyph, ink: Ink, line: u32) {
        if let (Some(pixels), Some(fonts)) = (&mut self.pixels, &mut self.fonts) {
            let w = self.cell * (glyph.get_width() as u32 / 8);
            let mask = fonts.coverage(c, glyph, w, self.height);
            let border = ink == Ink::Code && (self.used == 0 || self.last != Ink::Code);
            for (y, row) in mask.chunks_exact(w as usize).enumerate() {
                let start =
                    ((line * self.height + y as u32) * self.width + self.used * self.cell) as usize;
                for (pixel, &coverage) in pixels[start..start + w as usize].iter_mut().zip(row) {
                    if coverage != 0 || *pixel != style::RULE {
                        *pixel = ink.index(coverage);
                    }
                }
                if border && row[0] < 96 {
                    pixels[start] = style::BORDER;
                }
            }
        }
    }

    pub(crate) fn thumbnail(&mut self, image: &HistoryImage, seq: u64) -> Result<(), LayoutError> {
        // 预检只预留固定区域。即使绘制时原件不可读，分页和计费也完全一致。
        let rows = (thumbnail::HEIGHT / self.height).min(self.rows);
        let height = rows * self.height;
        self.add_rows(rows)?;
        if self.pixels.is_none() {
            return Ok(());
        }
        let caption;
        let label = if let Some(preview) = thumbnail::decode(image, self.width, height) {
            if let Some(pixels) = &mut self.pixels {
                let start = ((self.lines - rows) * self.height * self.width) as usize;
                for (line, src) in pixels[start..]
                    .chunks_exact_mut(self.width as usize)
                    .zip(preview.pixels.chunks_exact(preview.width))
                {
                    line[..preview.width].copy_from_slice(src);
                }
            }
            // 图片可能与正文分页。只在旁边能放下完整来源时标注，绝不覆盖图片。
            caption = format!("[#{seq} image]");
            let column = (preview.width as u32).div_ceil(self.cell) + 1;
            if column + caption.len() as u32 > self.columns {
                return Ok(());
            }
            self.used = column;
            caption.as_str()
        } else {
            "[image unavailable]"
        };
        // 复用已计费的第一行，窄页也不能挤出额外一页。
        for c in label.chars().take((self.columns - self.used) as usize) {
            self.paint_cell(
                c,
                unifont::get_glyph(c).unwrap_or(&MISSING),
                Ink::Meta,
                self.lines - rows,
            );
            self.used += 1;
        }
        self.used = 0;
        Ok(())
    }

    fn end_page(&mut self) -> Result<(), LayoutError> {
        if let Some(pixels) = &mut self.pixels {
            let width = self.width;
            let height = self.lines * self.height;
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, width, height);
                encoder.set_color(png::ColorType::Indexed);
                encoder.set_palette(style::palette());
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().map_err(|_| LayoutError::Encoding)?;
                writer
                    .write_image_data(pixels)
                    .map_err(|_| LayoutError::Encoding)?;
                writer.finish().map_err(|_| LayoutError::Encoding)?;
            }
            self.output.pngs.push(Frame { width, height, png });
            pixels.clear();
        }
        self.lines = 0;
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<Rendered, LayoutError> {
        if self.lines > 0 {
            self.end_page()?;
        }
        Ok(self.output)
    }
}

#[test]
fn partial_pages_charge_exactly_and_indexed_ink_has_coverage() {
    let text = "ab中\n\ncd文";
    let mut grid = Grid::count(
        &SnapConfig {
            columns: 2,
            rows_per_frame: 3,
            ..Default::default()
        },
        28,
        3,
    )
    .unwrap();
    grid.extend(text).unwrap();
    assert_eq!((grid.frames, grid.tokens), (2, 3));
    grid.extend("xy").unwrap();
    assert_eq!(grid.push('z', Ink::Text), Err(LayoutError::OverBudget(4)));
    assert!(grid.pixels.is_none() && grid.output.pngs.is_empty());
    let pages = render(text, 2, 3).pngs;
    assert_eq!(pages.len(), 2);
    assert_eq!((pages[0].height, pages[1].height), (42, 14));
    let decoder = png::Decoder::new(std::io::Cursor::new(&pages[0].png));
    let mut reader = decoder.read_info().unwrap();
    assert_eq!(reader.info().bit_depth, png::BitDepth::Eight);
    assert_eq!(reader.info().color_type, png::ColorType::Indexed);
    let mut bytes = vec![0; 12 * 42];
    reader.next_frame(&mut bytes).unwrap();
    let han = &bytes[12 * 14..12 * 28];
    assert!(han.iter().any(|&v| (1..11).contains(&v)));
    assert!(han.iter().any(|&v| v >= 10));
}

#[test]
fn actual_page_size_is_bounded_even_when_patches_are_cheap() {
    let mut short = Grid::count(
        &SnapConfig {
            rows_per_frame: u32::MAX,
            ..Default::default()
        },
        28,
        35,
    )
    .unwrap();
    short.extend("a").unwrap();
    assert_eq!(short.tokens, 35);
    assert_eq!(render("a", 160, u32::MAX).pngs[0].height, 14);
    let mut wide = Grid::count(
        &SnapConfig {
            columns: 524288,
            ..Default::default()
        },
        1024,
        4096,
    )
    .unwrap();
    assert_eq!(wide.push('a', Ink::Text), Err(LayoutError::PageTooLarge));
    assert!(wide.pixels.is_none() && wide.output.pngs.is_empty());
    assert!(render("a", 524288, 64).pngs.is_empty());
}
