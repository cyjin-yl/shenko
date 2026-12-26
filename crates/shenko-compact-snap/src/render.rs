//! Deterministic text → grayscale PNG frames.
//!
//! Glyphs come from GNU Unifont (whole BMP: 8×16 halfwidth, 16×16 fullwidth),
//! so Chinese, Latin, digits, paths and code share one legible grid. Each
//! fullwidth glyph takes two cells. Characters outside the BMP (emoji, rare
//! ideographs) have no glyph: callers replace them with the explicit ASCII
//! marker [`escape`] before rendering, and a record whose glyph-less share is
//! too high to read back as text is refused instead of shipped as if legible.
const CELL_W: u32 = 8;
const CELL_H: u32 = 16;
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
pub fn render(text: &str, columns: u32, rows: u32) -> Rendered {
    let mut grid = Grid::new(columns, rows, u64::MAX);
    grid.extend(text).expect("an in-memory string cannot exceed u64 rows");
    grid.render()
}

/// Layout and admission share the exact wrapping used by the PNG encoder.
/// Empty lines use no space. A partially occupied last page pays for its
/// actual height, rounded up to patches independently from full pages.
pub(crate) struct Grid {
    columns: u32,
    rows: u32,
    max_lines: u64,
    lines: Vec<Vec<&'static unifont::Glyph>>,
    used: u32,
    unrenderable: u64,
}

impl Grid {
    fn new(columns: u32, rows: u32, max_lines: u64) -> Self {
        Self { columns, rows, max_lines, lines: Vec::new(), used: 0, unrenderable: 0 }
    }

    pub(crate) fn bounded(columns: u32, rows: u32, patch: u32, room: u32) -> Option<Self> {
        if columns < 2 || rows == 0 || patch == 0 { return None; }
        let width = columns.checked_mul(CELL_W)?;
        let height = rows.checked_mul(CELL_H)?;
        let across = u64::from(width.div_ceil(patch));
        let full = across * u64::from(height.div_ceil(patch));
        let room = u64::from(room);
        let lines = room / full * u64::from(rows)
            + (room % full / across) * u64::from(patch) / u64::from(CELL_H);
        Some(Self::new(columns, rows, lines))
    }

    pub(crate) fn extend(&mut self, text: &str) -> Result<(), ()> {
        for c in text.chars() { self.push(c)?; }
        Ok(())
    }

    pub(crate) fn push(&mut self, c: char) -> Result<(), ()> {
        if c == '\n' {
            self.used = 0;
            return Ok(());
        }
        let glyph = unifont::get_glyph(c).unwrap_or_else(|| {
            self.unrenderable += 1;
            &MISSING
        });
        let cells = glyph.get_width() as u32 / CELL_W;
        if self.used == 0 || self.used + cells > self.columns {
            if self.lines.len() as u64 >= self.max_lines { return Err(()); }
            self.lines.push(Vec::new());
            self.used = 0;
        }
        self.lines.last_mut().expect("a nonempty row exists").push(glyph);
        self.used += cells;
        Ok(())
    }

    pub(crate) fn render(self) -> Rendered {
        let Self { columns, rows, lines, unrenderable, .. } = self;
        let mut pngs = Vec::new();
        for page in lines.chunks(rows as usize) {
            let width = columns * CELL_W;
            let height = page.len() as u32 * CELL_H;
            let mut pixels = vec![255u8; width as usize * height as usize];
            for (row, line) in page.iter().enumerate() {
                let mut x0 = 0;
                for glyph in line {
                    for y in 0..CELL_H as usize {
                        for x in 0..glyph.get_width() {
                            if glyph.get_pixel(x, y) {
                                let px = x0 + x as u32;
                                let py = row as u32 * CELL_H + y as u32;
                                pixels[py as usize * width as usize + px as usize] = 0;
                            }
                        }
                    }
                    x0 += glyph.get_width() as u32;
                }
            }
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, width, height);
                encoder.set_color(png::ColorType::Grayscale);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().expect("in-memory PNG header");
                writer.write_image_data(&pixels).expect("in-memory PNG data");
            }
            pngs.push(Frame { width, height, png });
        }
        Rendered { pngs, unrenderable }
    }
}

#[test]
fn bounded_layout_charges_partial_pages_and_keeps_the_same_pixels() {
    // 16 px wide, 48 px per full page. Three patches admit exactly four rows.
    let text = "ab中\n\ncd文";
    let mut grid = Grid::bounded(2, 3, 28, 3).unwrap();
    grid.extend(text).unwrap();
    assert!(grid.push('x').is_err());
    let pages = grid.render().pngs;
    assert_eq!(pages.len(), 2);
    assert_eq!((pages[0].height, pages[1].height), (48, 16));
    for (page, original) in pages.iter().zip(render(text, 2, 3).pngs) {
        assert_eq!(page.png, original.png);
    }
    assert!(Grid::bounded(2, 3, 28, 2).unwrap().extend(text).is_err());
}
