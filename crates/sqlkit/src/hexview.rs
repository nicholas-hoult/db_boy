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
}
