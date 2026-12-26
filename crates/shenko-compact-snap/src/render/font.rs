//! 使用独立的小字形蒙版，整页始终只存一个调色板索引。
use std::{collections::HashMap, io::Read, path::Path};
use tiny_skia::{FillRule, Mask, PathBuilder, Transform};
use ttf_parser::{Face, OutlineBuilder};

const EMBEDDED: &[u8] = include_bytes!("../../fonts/SnapMono.otf");
const MAX_FONT_BYTES: u64 = 24 * 1024 * 1024;

pub(super) fn external(path: Option<&Path>) -> Option<Vec<u8>> {
    let path = path?;
    let meta = path.metadata().ok()?;
    if !meta.is_file() || meta.len() > MAX_FONT_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .ok()?
        .take(MAX_FONT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    (bytes.len() as u64 <= MAX_FONT_BYTES).then_some(bytes)
}

struct Outline(PathBuilder);
impl OutlineBuilder for Outline {
    fn move_to(&mut self, x: f32, y: f32) {
        self.0.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.0.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.0.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.0.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.0.close();
    }
}

pub(super) struct Fonts<'a> {
    faces: [Option<Face<'a>>; 2],
    cache: HashMap<char, Vec<u8>>,
}

impl<'a> Fonts<'a> {
    pub(super) fn new(external: Option<&'a [u8]>) -> Self {
        Self {
            faces: [
                external.and_then(|data| Face::parse(data, 0).ok()),
                Face::parse(EMBEDDED, 0).ok(),
            ],
            cache: HashMap::new(),
        }
    }

    pub(super) fn coverage(&mut self, c: char, glyph: &unifont::Glyph, w: u32, h: u32) -> &[u8] {
        // 同一份排版字号不变。即便文本全是不同汉字，缓存也不随历史增长。
        if self.cache.len() >= 512 {
            self.cache.clear();
        }
        self.cache.entry(c).or_insert_with(|| {
            for face in self.faces.iter().flatten() {
                if let Some(mask) = rasterize(face, c, w, h) {
                    return mask;
                }
            }
            // 对内置点阵做面积采样，细笔画不因最近邻缩小而消失。
            let mut mask = vec![0u8; (w * h) as usize];
            let sw = glyph.get_width() as u32;
            for y in 0..h - 2 {
                for x in 0..w {
                    let mut area = 0;
                    for sy in y * 16 / (h - 2)..((y + 1) * 16).div_ceil(h - 2) {
                        let dy =
                            ((sy + 1) * (h - 2)).min((y + 1) * 16) - (sy * (h - 2)).max(y * 16);
                        for sx in x * sw / w..((x + 1) * sw).div_ceil(w) {
                            if glyph.get_pixel(sx as usize, sy as usize) {
                                area +=
                                    dy * (((sx + 1) * w).min((x + 1) * sw) - (sx * w).max(x * sw));
                            }
                        }
                    }
                    mask[((y + 1) * w + x) as usize] = (area * 255 / (16 * sw)) as u8;
                }
            }
            mask
        })
    }
}

fn rasterize(face: &Face<'_>, c: char, w: u32, h: u32) -> Option<Vec<u8>> {
    let id = face.glyph_index(c)?;
    let mut outline = Outline(PathBuilder::new());
    let bounds = face.outline_glyph(id, &mut outline)?;
    let path = outline.0.finish()?;
    let scale = (h - 2) as f32 / f32::from(face.units_per_em());
    let advance = f32::from(face.glyph_hor_advance(id)?).max(1.0);
    let sx = (w as f32 / advance).min(scale);
    let tx = (w as f32 - advance * sx) * 0.5;
    let baseline = (1.0 + (h - 2) as f32 * 0.88).round();
    let ty = baseline
        .min(h as f32 + f32::from(bounds.y_min) * scale)
        .max(f32::from(bounds.y_max) * scale);
    let mut mask = Mask::new(w, h)?;
    mask.fill_path(
        &path,
        FillRule::Winding,
        true,
        Transform::from_row(sx, 0., 0., -scale, tx, ty),
    );
    Some(mask.data().to_vec())
}
