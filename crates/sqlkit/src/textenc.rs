//! 文本文件的编码识别：把读进来的字节变成 `String`。
//!
//! 为什么单独测：打开 .sql / 导入 .csv 原来直接 `read_to_string`，文件不是 UTF-8 就只得到一句
//! `stream did not contain valid UTF-8`。国内常见的 Excel「Unicode 文本」导出是带 BOM 的 UTF-16，
//! 带 BOM 的 UTF-8 也很常见；这两种可以确定地识别。认不出的（如 GBK）要给出看得懂的提示，
//! 而不是悄悄按 `from_utf8_lossy` 把汉字变成 `�` 再导入。无 IO，无 UI 依赖。

/// 字节 → 文本。识别 UTF-8（含 BOM）、UTF-16LE / BE（必须带 BOM）；BOM 会被去掉。
/// 其它编码返回带翻译键 `err.file_encoding` 的错误。
pub fn decode(b: &[u8]) -> Result<String, String> {
    if let Some(rest) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return utf8(rest);
    }
    if let Some(rest) = b.strip_prefix(&[0xFF, 0xFE]) {
        return utf16(rest, true);
    }
    if let Some(rest) = b.strip_prefix(&[0xFE, 0xFF]) {
        return utf16(rest, false);
    }
    utf8(b)
}

fn bad() -> String {
    crate::errcode::coded("文件不是 UTF-8 / UTF-16 编码（常见于 GBK 的 CSV）：请先用编辑器另存为 UTF-8 再打开", "err.file_encoding", &[])
}

fn utf8(b: &[u8]) -> Result<String, String> {
    String::from_utf8(b.to_vec()).map_err(|_| bad())
}

fn utf16(b: &[u8], le: bool) -> Result<String, String> {
    if b.len() % 2 != 0 {
        return Err(bad());
    }
    let units: Vec<u16> = b.chunks_exact(2).map(|p| if le { u16::from_le_bytes([p[0], p[1]]) } else { u16::from_be_bytes([p[0], p[1]]) }).collect();
    String::from_utf16(&units).map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn utf16_bytes(s: &str, le: bool) -> Vec<u8> {
        let mut out = if le { vec![0xFF, 0xFE] } else { vec![0xFE, 0xFF] };
        for u in s.encode_utf16() {
            out.extend_from_slice(&if le { u.to_le_bytes() } else { u.to_be_bytes() });
        }
        out
    }

    #[test]
    fn plain_and_bom_utf8() {
        assert_eq!(decode("id,名字\n1,张三".as_bytes()).unwrap(), "id,名字\n1,张三");
        let mut with_bom = vec![0xEF, 0xBB, 0xBF];
        with_bom.extend_from_slice("a,b".as_bytes());
        assert_eq!(decode(&with_bom).unwrap(), "a,b", "BOM 要去掉");
        assert_eq!(decode(b"").unwrap(), "");
    }

    #[test]
    fn utf16_with_bom_either_endianness() {
        // Excel「Unicode 文本」：UTF-16LE + BOM + 制表符分隔；含 BMP 之外的字符（代理对）
        let s = "id\t名字\n1\t张三😀";
        assert_eq!(decode(&utf16_bytes(s, true)).unwrap(), s);
        assert_eq!(decode(&utf16_bytes(s, false)).unwrap(), s);
    }

    #[test]
    fn undecodable_input_is_a_translatable_error_not_replacement_characters() {
        // GBK 编码的「名字」：D5 C5 D0 D5 不是合法 UTF-8
        let gbk = [b'a', b',', 0xC3, 0xFB, 0xD7, 0xD6, b'\n'];
        let e = decode(&gbk).unwrap_err();
        assert!(e.contains("err.file_encoding"), "{e:?}");
        assert!(crate::errcode::plain(&e).contains("UTF-8"));
        // UTF-16 字节数是奇数 / 代理对不成对
        assert!(decode(&[0xFF, 0xFE, 0x61]).is_err());
        assert!(decode(&[0xFF, 0xFE, 0x00, 0xD8]).is_err());
    }
}
