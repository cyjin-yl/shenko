use super::*;
use shenko_types::object::Digest;

#[test]
fn syntax_changes_ink_and_code_background_without_moving_text() {
    let page = render("# H\n**B** *i* `x`\n```\nlet v\n```\n> q\nz", 20, 8)
        .pngs
        .remove(0);
    let mut decoder = png::Decoder::new(page.png.as_slice());
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().unwrap();
    let mut rgb = vec![0; reader.output_buffer_size()];
    reader.next_frame(&mut rgb).unwrap();
    let pixel = |x, y| {
        let i = (y * 120 + x) * 3;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    };
    let darkest = |col: usize, line: usize| {
        (0..84)
            .map(|i| pixel(col * 6 + i % 6, line * 14 + i / 6))
            .min_by_key(|p| p.iter().map(|v| u16::from(*v)).sum::<u16>())
            .unwrap()
    };
    assert_eq!(pixel(12, 0), [255; 3]);
    let warm = darkest(2, 0);
    assert!(warm[0] < 205 && warm[0] > warm[2] + 60);
    for col in [0, 1, 3, 4] {
        assert_eq!(darkest(col, 1), [255; 3]);
    }
    assert_eq!(pixel(12, 14), [255, 232, 177]);
    let bold = darkest(2, 1);
    assert!(bold[0] < 205 && bold[0] > bold[2] + 60);
    assert!(darkest(7, 1)[2] > darkest(7, 1)[1] + 30);
    assert!(darkest(2, 5)[2] > darkest(2, 5)[1] + 30);
    assert_eq!(pixel(60, 14), [81, 131, 149]);
    assert_eq!(pixel(67, 14), [235; 3]);
    assert_eq!(pixel(0, 42), [81, 131, 149]);
    assert_eq!(pixel(19, 42), [235; 3]);
    assert_eq!(pixel(1, 84), [255; 3]);
}

#[test]
fn emphasis_keeps_literal_stars_and_never_pairs_across_truncation() {
    let text = "`**x**` var__id **a**\n```\n**b**\n```\n**cut**";
    let limit = text.len() - 1;
    let mut syntax = Syntax::default();
    let visible: String = text
        .char_indices()
        .take(limit)
        .map(|(i, c)| syntax.next(&text[i..], c, limit - i).0)
        .collect();
    assert_eq!(visible, "`**x**` var__id   a  \n```\n**b**\n```\n**cut*");
}

#[test]
fn small_font_and_missing_file_preserve_fallback_and_page_reuse() {
    let config = crate::SnapCompact::config_from_json(&serde_json::json!({
        "font_px":10, "font_path":"missing/snap-font.otf", "columns":4, "rows_per_frame":1
    }))
    .unwrap();
    let mut painter = Painter::new(&config);
    assert!(painter.external.is_none());
    let mut grid = Grid::paint(&config, &mut painter).unwrap();
    grid.extend("中A").unwrap();
    let first = grid.pixels.as_ref().unwrap();
    assert_eq!(first.len(), 20 * 12);
    let address = first.as_ptr();
    assert!(first.iter().any(|&v| (1..11).contains(&v)));
    grid.extend("\n龘").unwrap();
    let second = grid.pixels.as_ref().unwrap();
    assert_eq!(address, second.as_ptr());
    assert!(second.iter().any(|&v| v > 0));
    assert!(
        second
            .as_chunks::<20>()
            .0
            .iter()
            .all(|row| row[10..].iter().all(|&v| v == 0))
    );
    assert_eq!(grid.finish().unwrap().unrenderable, 0);
    assert!(crate::SnapCompact::config_from_json(&serde_json::json!({"font_px": 9})).is_err());
}

#[test]
fn thumbnail_preflight_and_oversize_never_read_the_original() {
    let config = SnapConfig {
        columns: 56,
        ..Default::default()
    };
    let image = HistoryImage::new(Digest::blake3(&[]), 4 * 1024 * 1024 + 1, |_| {
        panic!("不应读取超限图片")
    });
    let mut count = Grid::count(&config, 28, 47).unwrap();
    assert_eq!(count.thumbnail(&image, 7), Err(LayoutError::OverBudget(48)));
    assert!(count.pixels.is_none() && count.output.pngs.is_empty());
    let mut painter = Painter::new(&config);
    let mut grid = Grid::paint(&config, &mut painter).unwrap();
    grid.thumbnail(&image, 7).unwrap();
    let pixels = grid.pixels.as_ref().unwrap();
    assert_eq!(pixels.len(), 336 * 112);
    assert!(pixels[..336 * 14].iter().any(|&v| v > Ink::Meta.index(0)));
    assert!(pixels[336 * 14..].iter().all(|&v| v == 0));
}

#[test]
fn sequential_jpeg_is_reduced_to_a_bounded_color_preview() {
    // 384×224 的纯蓝顺序 JPEG，解码器先以 1/2 尺寸做 IDCT。
    let data = include_bytes!("../../tests/fixtures/blue.jpg");
    let image = HistoryImage::new(Digest::blake3(data), data.len() as u64, move |limit| {
        assert_eq!(limit, data.len() + 1);
        Some(data.to_vec())
    });
    let preview = thumbnail::decode(&image, 960, 896).unwrap();
    assert_eq!(preview.width, 192);
    assert_eq!(preview.pixels.len(), 192 * 112);
    assert!(preview.pixels.iter().all(|&v| v == style::PHOTO + 4));
}
