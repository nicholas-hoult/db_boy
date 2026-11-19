//! 二进制单元格预览：识别文件类型、生成十六进制转储、完整十六进制文本（#1 单元格十六进制预览）。
//!
//! 为什么单独测：转储每行的对齐和"最后一行补空格"出错，界面上 `|…|` 列就会错位，没法逐字节对照；
//! 类型识别按文件头魔数，误判（比如把随机数据说成 PNG）会误导用户，所以头不完整时必须返回 None。
//! 无 IO，无 UI 依赖。

/// 能识别出的内容类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Png,
    Jpeg,
    Gif,
    Webp,
    Pdf,
    Zip,
    Gzip,
    Sqlite,
    /// 合法 UTF-8 且不含除 \t \n \r 以外的控制字符
    Text,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Png => "PNG",
            Kind::Jpeg => "JPEG",
            Kind::Gif => "GIF",
            Kind::Webp => "WebP",
            Kind::Pdf => "PDF",
            Kind::Zip => "ZIP",
            Kind::Gzip => "GZIP",
            Kind::Sqlite => "SQLite",
            Kind::Text => "Text",
        }
    }
}

/// 按文件头识别类型；头不完整或不认识返回 None。
pub fn sniff(b: &[u8]) -> Option<Kind> {
    if b.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(Kind::Png)
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(Kind::Jpeg)
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some(Kind::Gif)
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some(Kind::Webp)
    } else if b.starts_with(b"%PDF-") {
        Some(Kind::Pdf)
    } else if b.starts_with(&[b'P', b'K', 0x03, 0x04]) {
        Some(Kind::Zip)
    } else if b.starts_with(&[0x1F, 0x8B]) {
        Some(Kind::Gzip)
    } else if b.starts_with(b"SQLite format 3\0") {
        Some(Kind::Sqlite)
    } else if is_text(b) {
        Some(Kind::Text)
    } else {
        None
    }
}

fn is_text(b: &[u8]) -> bool {
    if b.is_empty() {
        return false;
    }
    match std::str::from_utf8(b) {
        Ok(s) => s.chars().all(|c| !c.is_control() || matches!(c, '\t' | '\n' | '\r')),
        Err(_) => false,
    }
}

/// 能直接画出来的位图格式
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Raster {
    Png,
    Jpeg,
    Gif,
    Webp,
}

/// 图片预览的大小上限：太大的位图解码会卡住界面
pub const PREVIEW_MAX: usize = 4 * 1024 * 1024;

/// 这段字节能不能当图片预览：按文件头识别，只认 PNG/JPEG/GIF/WebP，且不超过 [`PREVIEW_MAX`]。
pub fn raster(b: &[u8]) -> Option<Raster> {
    if b.len() > PREVIEW_MAX {
        return None;
    }
    match sniff(b)? {
        Kind::Png => Some(Raster::Png),
        Kind::Jpeg => Some(Raster::Jpeg),
        Kind::Gif => Some(Raster::Gif),
        Kind::Webp => Some(Raster::Webp),
        _ => None,
    }
}

/// 读出图片宽高（像素），只看文件头、不解码；认不出或宽高为 0 返回 None。WebP 有三种编码，暂不读。
pub fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    let be32 = |i: usize| b.get(i..i + 4).map(|x| u32::from_be_bytes([x[0], x[1], x[2], x[3]]));
    let wh = match sniff(b)? {
        Kind::Png if b.get(12..16) == Some(b"IHDR") => (be32(16)?, be32(20)?),
        Kind::Gif => {
            let x = b.get(6..10)?;
            (u16::from_le_bytes([x[0], x[1]]) as u32, u16::from_le_bytes([x[2], x[3]]) as u32)
        }
        Kind::Jpeg => jpeg_size(b)?,
        _ => return None,
    };
    (wh.0 > 0 && wh.1 > 0).then_some(wh)
}

/// 逐个段往后跳，找到 SOF（帧头）读宽高；遇到图像数据（SOS）还没找到就放弃。
fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    let mut i = 2;
    loop {
        if *b.get(i)? != 0xFF {
            return None;
        }
        let m = *b.get(i + 1)?;
        match m {
            0xFF => i += 1, // 填充字节
            0x01 | 0xD0..=0xD8 => i += 2, // 没有长度的标记
            0xD9 | 0xDA => return None,
            _ => {
                let len = u16::from_be_bytes([*b.get(i + 2)?, *b.get(i + 3)?]) as usize;
                // C4 = DHT、C8 = JPG、CC = DAC，虽然落在 C0..=CF 里，但不是帧头
                if matches!(m, 0xC0..=0xCF) && !matches!(m, 0xC4 | 0xC8 | 0xCC) {
                    let h = u16::from_be_bytes([*b.get(i + 5)?, *b.get(i + 6)?]) as u32;
                    let w = u16::from_be_bytes([*b.get(i + 7)?, *b.get(i + 8)?]) as u32;
                    return Some((w, h));
                }
                i += 2 + len;
            }
        }
    }
}

/// 预览显示尺寸：比框大就等比缩进框里；本来就能放下的小图按整数倍放大到最长边不小于 `min_side`（不超过框），
/// 避免 16×16 的图标缩成一个看不清的小点。宽高必须大于 0。
pub fn fit_size(w: u32, h: u32, box_w: f32, box_h: f32, min_side: f32) -> (f32, f32) {
    let (w, h) = (w as f32, h as f32);
    let room = (box_w / w).min(box_h / h);
    let k = if room < 1.0 { room } else { (min_side / w.max(h)).floor().clamp(1.0, room.floor()) };
    (w * k, h * k)
}

/// 全部字节转小写十六进制（无分隔、无 0x 前缀）。
pub fn to_hex(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push_str(&format!("{x:02x}"));
    }
    s
}

/// 转储最多 `max_bytes`（上限 65536）字节，每行 `per_row` 字节：
/// `0000  89 50 4e 47 0d 0a 1a 0a  |.PNG....|`，不足一行时补空格让 `|` 对齐。
pub fn dump(b: &[u8], max_bytes: usize, per_row: usize) -> Vec<String> {
    let per_row = per_row.max(1);
    let shown = &b[..b.len().min(max_bytes.min(0x10000))];
    shown
        .chunks(per_row)
        .enumerate()
        .map(|(i, chunk)| {
            let mut hex = String::new();
            for j in 0..per_row {
                match chunk.get(j) {
                    Some(x) => hex.push_str(&format!("{x:02x}")),
                    None => hex.push_str("  "),
                }
                if j + 1 < per_row {
                    hex.push(' ');
                }
            }
            let ascii: String = chunk.iter().map(|&x| if (0x20..0x7F).contains(&x) { x as char } else { '.' }).collect();
            format!("{:04x}  {hex}  |{ascii}|", i * per_row)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniff_recognizes_common_headers() {
        assert_eq!(sniff(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0]), Some(Kind::Png));
        assert_eq!(sniff(&[0xFF, 0xD8, 0xFF, 0xE0]), Some(Kind::Jpeg));
        assert_eq!(sniff(b"GIF89a\x01\x00"), Some(Kind::Gif));
        assert_eq!(sniff(b"GIF87a\x01\x00"), Some(Kind::Gif));
        assert_eq!(sniff(b"RIFF\x24\x00\x00\x00WEBPVP8 "), Some(Kind::Webp));
        assert_eq!(sniff(b"%PDF-1.7\n"), Some(Kind::Pdf));
        assert_eq!(sniff(&[b'P', b'K', 3, 4, 0]), Some(Kind::Zip));
        assert_eq!(sniff(&[0x1F, 0x8B, 8, 0]), Some(Kind::Gzip));
        assert_eq!(sniff(b"SQLite format 3\0\x10\x00"), Some(Kind::Sqlite));
    }

    #[test]
    fn sniff_incomplete_or_wrong_header_is_not_guessed() {
        // PNG 头只有前 4 字节：不能断言是 PNG
        assert_ne!(sniff(&[0x89, b'P', b'N', b'G']), Some(Kind::Png));
        // RIFF 但不是 WEBP（比如 WAV）
        assert_ne!(sniff(b"RIFF\x24\x00\x00\x00WAVEfmt "), Some(Kind::Webp));
        // GIF 版本号不对
        assert_ne!(sniff(b"GIF90a"), Some(Kind::Gif));
        assert_eq!(sniff(&[0x00, 0x01, 0x02, 0xFE]), None);
        assert_eq!(sniff(&[]), None);
    }

    #[test]
    fn sniff_text_requires_utf8_without_control_chars() {
        assert_eq!(sniff("你好,\tworld\r\n".as_bytes()), Some(Kind::Text));
        assert_eq!(sniff(b"abc\x00def"), None);
        assert_eq!(sniff(&[0xC3, 0x28]), None); // 非法 UTF-8
    }

    #[test]
    fn to_hex_is_lowercase_and_contiguous() {
        assert_eq!(to_hex(&[0xde, 0xad, 0x00, 0x0f]), "dead000f");
        assert_eq!(to_hex(&[]), "");
    }

    #[test]
    fn dump_formats_offset_hex_and_ascii() {
        let d = dump(&[0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, b'A', b'b'], 100, 8);
        assert_eq!(d[0], "0000  00 01 02 03 04 05 06 07  |........|");
        assert_eq!(d[1], "0008  41 62                    |Ab|");
    }

    #[test]
    fn dump_pads_so_ascii_column_aligns() {
        let d = dump(&(0u8..11).collect::<Vec<_>>(), 100, 8);
        let bar = |s: &String| s.find('|').unwrap();
        assert_eq!(bar(&d[0]), bar(&d[1]));
    }

    #[test]
    fn dump_respects_max_bytes_and_marks_nonprintable() {
        let d = dump(&[0x7F, 0x20, 0x41, 0xFF], 2, 8);
        assert_eq!(d.len(), 1);
        assert!(d[0].ends_with("|. |"), "{}", d[0]);
        assert_eq!(dump(&[0u8; 100], 16, 8).len(), 2);
        assert!(dump(&[], 16, 8).is_empty());
    }

    #[test]
    fn dump_offsets_advance_by_row_width() {
        let d = dump(&[0u8; 40], 100, 16);
        assert!(d[1].starts_with("0010  "));
        assert!(d[2].starts_with("0020  "));
    }

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut v = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        v.extend_from_slice(b"IHDR");
        v.extend_from_slice(&w.to_be_bytes());
        v.extend_from_slice(&h.to_be_bytes());
        v
    }

    fn jpeg(w: u16, h: u16) -> Vec<u8> {
        let mut v = vec![0xFF, 0xD8];
        v.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]); // APP0，长度 16（含长度字段）
        v.extend_from_slice(&[0u8; 14]);
        v.extend_from_slice(&[0xFF, 0xC4, 0x00, 0x04, 0x00, 0x00]); // DHT：不能被当成帧头
        v.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08]);
        v.extend_from_slice(&h.to_be_bytes());
        v.extend_from_slice(&w.to_be_bytes());
        v
    }

    #[test]
    fn dimensions_png_gif_jpeg() {
        assert_eq!(dimensions(&png(16, 8)), Some((16, 8)));
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&[0x10, 0x00, 0x08, 0x00]);
        assert_eq!(dimensions(&gif), Some((16, 8)));
        assert_eq!(dimensions(&jpeg(640, 480)), Some((640, 480)));
    }

    #[test]
    fn dimensions_rejects_truncated_wrong_or_zero() {
        assert_eq!(dimensions(&png(16, 8)[..20]), None);
        let mut bad = png(16, 8);
        bad[12..16].copy_from_slice(b"XXXX");
        assert_eq!(dimensions(&bad), None);
        assert_eq!(dimensions(&png(0, 8)), None);
        // JPEG 到图像数据都没出现帧头
        assert_eq!(dimensions(&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02]), None);
        assert_eq!(dimensions(&[0xFF, 0xD8, 0xFF]), None);
        assert_eq!(dimensions(b"%PDF-1.7"), None);
        assert_eq!(dimensions(&[]), None);
    }

    #[test]
    fn raster_accepts_only_the_four_bitmap_formats() {
        assert_eq!(raster(&png(1, 1)), Some(Raster::Png));
        assert_eq!(raster(&jpeg(1, 1)), Some(Raster::Jpeg));
        assert_eq!(raster(b"GIF89a\x01\x00\x01\x00"), Some(Raster::Gif));
        assert_eq!(raster(b"RIFF\x24\x00\x00\x00WEBPVP8 "), Some(Raster::Webp));
        assert_eq!(raster(b"%PDF-1.7\n"), None);
        assert_eq!(raster("plain text".as_bytes()), None);
        assert_eq!(raster(&[]), None);
    }

    #[test]
    fn raster_refuses_oversized_images() {
        let mut big = png(1, 1);
        big.resize(PREVIEW_MAX, 0);
        assert_eq!(raster(&big), Some(Raster::Png));
        big.push(0);
        assert_eq!(raster(&big), None);
    }

    #[test]
    fn fit_size_shrinks_big_images_keeping_aspect() {
        assert_eq!(fit_size(1000, 500, 280., 200., 64.), (280., 140.));
        assert_eq!(fit_size(500, 1000, 280., 200., 64.), (100., 200.));
    }

    #[test]
    fn fit_size_enlarges_tiny_images_by_whole_factors_within_the_box() {
        assert_eq!(fit_size(16, 16, 280., 200., 64.), (64., 64.));
        // 框太小时放大倍数受框限制
        assert_eq!(fit_size(10, 10, 20., 20., 64.), (20., 20.));
    }

    #[test]
    fn fit_size_leaves_medium_images_alone() {
        assert_eq!(fit_size(200, 100, 280., 200., 64.), (200., 100.));
        assert_eq!(fit_size(270, 10, 280., 200., 64.), (270., 10.));
    }
}
