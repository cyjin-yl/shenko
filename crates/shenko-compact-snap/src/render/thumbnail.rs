//! 每次只读一件已核验的 CAS 原件。PNG 逐行采样，JPEG 使用有界的 IDCT 降采样。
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
    let width = width.min(WIDTH);
    let height = height.min(HEIGHT);
    if data.starts_with(&[0xff, 0xd8]) {
        return jpeg(&data, width, height);
    }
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
    let (tw, th) = fit(w, h, width, height);
    let mut pixels = Vec::with_capacity((tw * th) as usize);
    let mut next = 0;
    for y in 0..h {
        let row = reader.next_row().ok()??;
        if next == th || y != (2 * next + 1) * h / (2 * th) {
            continue;
        }
        next += 1;
        sample(&mut pixels, row.data(), channels, w, tw)?;
    }
    reader.finish().ok()?;
    (next == th).then_some(Preview {
        width: tw as usize,
        pixels,
    })
}

fn fit(w: u32, h: u32, width: u32, height: u32) -> (u32, u32) {
    let scale = (width as f32 / w as f32)
        .min(height as f32 / h as f32)
        .min(1.0);
    let tw = ((w as f32 * scale) as u32).max(1);
    let th = ((h as f32 * scale) as u32).max(1);
    (tw, th)
}

fn sample(pixels: &mut Vec<u8>, row: &[u8], channels: usize, w: u32, tw: u32) -> Option<()> {
    for x in 0..tw {
        let start = ((2 * x + 1) * w / (2 * tw)) as usize * channels;
        let (r, g, b, a) = match *row.get(start..start + channels)? {
            [l] => (l, l, l, 255),
            [l, a] => (l, l, l, a),
            [r, g, b] => (r, g, b, 255),
            [r, g, b, a] => (r, g, b, a),
            _ => return None,
        };
        let level = |v: u8| {
            let white = 255 - u16::from(255 - v) * u16::from(a) / 255;
            ((white * 4 + 127) / 255) as u8
        };
        pixels.push(PHOTO + 25 * level(r) + 5 * level(g) + level(b));
    }
    Some(())
}

fn jpeg(data: &[u8], width: u32, height: u32) -> Option<Preview> {
    use jpeg_decoder::{CodingProcess, Decoder, PixelFormat};
    // 只允许顺序 DCT，避免渐进式解码器保留原分辨率的全图系数。
    let mut decoder = Decoder::new(data);
    let limit = (2 * WIDTH * 2 * HEIGHT * 3) as usize;
    decoder.set_max_decoding_buffer_size(limit);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let (w, h) = (u32::from(info.width), u32::from(info.height));
    if info.coding_process != CodingProcess::DctSequential
        || w == 0
        || h == 0
        || w.max(h) > 4096
        || w * h > MAX_SOURCE_PIXELS
        || !matches!(info.pixel_format, PixelFormat::L8 | PixelFormat::RGB24)
    {
        return None;
    }
    let (tw, th) = fit(w, h, width, height);
    let (dw, dh) = decoder.scale(tw as u16, th as u16).ok()?;
    let (dw, dh) = (u32::from(dw), u32::from(dh));
    if dw == 0 || dh == 0 || dw > 2 * WIDTH || dh > 2 * HEIGHT {
        return None;
    }
    let channels = info.pixel_format.pixel_bytes();
    let stride = channels * dw as usize;
    let reduced = decoder.decode().ok()?;
    if reduced.len() != stride * dh as usize {
        return None;
    }
    let mut pixels = Vec::with_capacity((tw * th) as usize);
    for y in 0..th {
        let start = ((2 * y + 1) * dh / (2 * th)) as usize * stride;
        sample(
            &mut pixels,
            reduced.get(start..start + stride)?,
            channels,
            dw,
            tw,
        )?;
    }
    Some(Preview {
        width: tw as usize,
        pixels,
    })
}
