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
// A large vision patch can make even a multi-GiB bitmap look cheap.
// Bound the actual grayscale page independently of token accounting.
const MAX_PAGE_PIXELS: u64 = 16 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub(crate) enum LayoutError {
    PageTooLarge,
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
    let mut pixels = Vec::new();
    let Some(mut grid) = Grid::paint(columns, rows, &mut pixels) else {
        return Rendered { pngs: Vec::new(), unrenderable: text.chars().count() as u64 };
    };
    if grid.extend(text).is_err() {
        return Rendered { pngs: Vec::new(), unrenderable: text.chars().count() as u64 };
    }
    grid.finish()
}

/// The counter and the encoder share wrapping and pagination. The counter
/// holds no glyphs or pixels. Painting reuses one grayscale bitmap across pages.
pub(crate) struct Grid<'a> {
    columns: u32,
    rows: u32,
    patch: u32,
    room: u32,
    used: u32,
    lines: u32,
    pub frames: u32,
    pub tokens: u32,
    pixels: Option<&'a mut Vec<u8>>,
    output: Rendered,
}

impl<'a> Grid<'a> {
    pub(crate) fn count(columns: u32, rows: u32, patch: u32, room: u32) -> Option<Self> {
        if columns < 2 || rows == 0 || patch == 0 { return None; }
        columns.checked_mul(CELL_W)?;
        Some(Self {
            columns, rows, patch, room, used: 0, lines: 0, frames: 0, tokens: 0,
            pixels: None, output: Rendered { pngs: Vec::new(), unrenderable: 0 },
        })
    }

    pub(crate) fn paint(columns: u32, rows: u32, pixels: &'a mut Vec<u8>) -> Option<Self> {
        let mut grid = Self::count(columns, rows, 1, u32::MAX)?;
        pixels.clear();
        grid.pixels = Some(pixels);
        Some(grid)
    }

    pub(crate) fn extend(&mut self, text: &str) -> Result<(), LayoutError> {
        for c in text.chars() { self.push(c)?; }
        Ok(())
    }

    pub(crate) fn push(&mut self, c: char) -> Result<(), LayoutError> {
        if c == '\n' {
            self.used = 0;
            return Ok(());
        }
        let glyph = unifont::get_glyph(c).unwrap_or_else(|| {
            self.output.unrenderable += 1;
            &MISSING
        });
        let cells = glyph.get_width() as u32 / CELL_W;
        if self.used == 0 || self.used + cells > self.columns {
            if self.lines == self.rows { self.end_page(); }
            let page_pixels = u64::from(self.columns * CELL_W) * (u64::from(self.lines) + 1) * u64::from(CELL_H);
            if page_pixels > MAX_PAGE_PIXELS {
                return Err(LayoutError::PageTooLarge);
            }
            if self.lines == 0 { self.frames += 1; }
            if let Some(pixels) = &mut self.pixels {
                // Reuse the allocation while clearing every row to white.
                pixels.resize(page_pixels as usize, 0xff);
            } else {
                let across = (self.columns * CELL_W).div_ceil(self.patch);
                let before = (self.lines * CELL_H).div_ceil(self.patch);
                let after = ((self.lines + 1) * CELL_H).div_ceil(self.patch);
                let charge = u64::from(self.tokens) + u64::from(across) * u64::from(after - before);
                if charge > u64::from(self.room) {
                    return Err(LayoutError::OverBudget(u32::try_from(charge).unwrap_or(u32::MAX)));
                }
                self.tokens = charge as u32;
            }
            self.lines += 1;
            self.used = 0;
        }
        if let Some(pixels) = &mut self.pixels {
            for y in 0..CELL_H as usize {
                let row = ((self.lines - 1) as usize * CELL_H as usize + y) * (self.columns * CELL_W) as usize;
                for x in 0..glyph.get_width() {
                    if glyph.get_pixel(x, y) {
                        pixels[row + (self.used * CELL_W) as usize + x] = 0;
                    }
                }
            }
        }
        self.used += cells;
        Ok(())
    }

    fn end_page(&mut self) {
        if let Some(pixels) = &mut self.pixels {
            let width = self.columns * CELL_W;
            let height = self.lines * CELL_H;
            let mut png = Vec::new();
            {
                let mut encoder = png::Encoder::new(&mut png, width, height);
                encoder.set_color(png::ColorType::Grayscale);
                encoder.set_depth(png::BitDepth::Eight);
                let mut writer = encoder.write_header().expect("in-memory PNG header");
                writer.write_image_data(pixels).expect("in-memory PNG data");
            }
            self.output.pngs.push(Frame { width, height, png });
            pixels.clear();
        }
        self.lines = 0;
    }

    pub(crate) fn finish(mut self) -> Rendered {
        if self.lines > 0 { self.end_page(); }
        self.output
    }
}

#[test]
fn partial_pages_charge_exactly_and_grayscale_pixels_match_unifont() {
    let text = "ab中\n\ncd文";
    let mut grid = Grid::count(2, 3, 28, 3).unwrap();
    grid.extend(text).unwrap();
    assert_eq!((grid.frames, grid.tokens), (2, 3));
    assert_eq!(grid.push('x'), Err(LayoutError::OverBudget(4)));
    assert!(grid.pixels.is_none() && grid.output.pngs.is_empty());
    let pages = render(text, 2, 3).pngs;
    assert_eq!(pages.len(), 2);
    assert_eq!((pages[0].height, pages[1].height), (48, 16));
    let mut decoder = png::Decoder::new(std::io::Cursor::new(&pages[0].png));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().unwrap();
    assert_eq!(reader.info().bit_depth, png::BitDepth::Eight);
    let mut bytes = vec![0; 16 * 48];
    reader.next_frame(&mut bytes).unwrap();
    let glyph = unifont::get_glyph('中').unwrap();
    for y in 0..16 {
        for x in 0..16 {
            assert_eq!(bytes[(16 + y) * 16 + x] == 0, glyph.get_pixel(x, y));
        }
    }
}

#[test]
fn actual_page_size_is_bounded_even_when_patches_are_cheap() {
    let mut short = Grid::count(160, u32::MAX, 28, 46).unwrap();
    short.extend("a").unwrap();
    assert_eq!(short.tokens, 46);
    assert_eq!(render("a", 160, u32::MAX).pngs[0].height, 16);
    let mut wide = Grid::count(524288, 64, 1024, 4096).unwrap();
    assert_eq!(wide.push('a'), Err(LayoutError::PageTooLarge));
    assert!(wide.pixels.is_none() && wide.output.pngs.is_empty());
    assert!(render("a", 524288, 64).pngs.is_empty());
}
