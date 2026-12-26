//! 每次只读一件已核验的 CAS 原件。逐行采样，整张原图从不展开为像素数组。
use super::style::PHOTO;
use shenko_context_policy::HistoryImage;

pub(super) const WIDTH: u32 = 192;
pub(super) const HEIGHT: u32 = 112;
const MAX_BYTES: usize = 4 * 1024 * 1024;
const MAX_SOURCE_PIXELS: u32 = 4 * 1024 * 1024;

pub(super) struct Preview {
    pub width: usize,
    pub pixels: Vec<u8>,
}

pub(super) fn decode(image: &HistoryImage, width: u32, height: u32) -> Option<Preview> {
    let data = image.read_verified(MAX_BYTES)?;
    let mut decoder =
        png::Decoder::new_with_limits(data.as_slice(), png::Limits { bytes: 1024 * 1024 });
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let info = decoder.read_header_info().ok()?;
    let (w, h) = (info.width, info.height);
    if info.interlaced
        || w == 0
        || h == 0
        || w.max(h) > 8192
        || w.checked_mul(h)? > MAX_SOURCE_PIXELS
    {
        return None;
    }
    let mut reader = decoder.read_info().ok()?;
    if reader.info().animation_control.is_some() {
        return None;
    }
    let channels = reader.output_color_type().0.samples();
    let scale = (width.min(WIDTH) as f32 / w as f32)
        .min(height.min(HEIGHT) as f32 / h as f32)
        .min(1.0);
    let tw = ((w as f32 * scale) as u32).max(1);
    let th = ((h as f32 * scale) as u32).max(1);
    let mut pixels = Vec::with_capacity((tw * th) as usize);
    let mut next = 0;
    for y in 0..h {
        let row = reader.next_row().ok()??;
        if next == th || y != (2 * next + 1) * h / (2 * th) {
            continue;
        }
        next += 1;
        for x in 0..tw {
            let start = ((2 * x + 1) * w / (2 * tw)) as usize * channels;
            let (r, g, b, a) = match row.data().get(start..start + channels)? {
                &[l] => (l, l, l, 255),
                &[l, a] => (l, l, l, a),
                &[r, g, b] => (r, g, b, 255),
                &[r, g, b, a] => (r, g, b, a),
                _ => return None,
            };
            let level = |v: u8| {
                let white = 255 - u16::from(255 - v) * u16::from(a) / 255;
                ((white * 4 + 127) / 255) as u8
            };
            pixels.push(PHOTO + 25 * level(r) + 5 * level(g) + level(b));
        }
    }
    reader.finish().ok()?;
    (next == th).then_some(Preview {
        width: tw as usize,
        pixels,
    })
}
