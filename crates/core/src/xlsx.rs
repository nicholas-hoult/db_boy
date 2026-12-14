//! XLSX 导出（rust_xlsxwriter）。
//!
//! 为什么单独测：Excel 有硬限制——每表 1,048,576 行、每个单元格 32,767 字符、工作表名 31 字符且不能含 `[]:*?/\`，
//! 数字只有 53 位精度。违反任何一条，轻则文件打不开（"发现无法读取的内容"），重则大整数悄悄变样。

use crate::value::{Column, Value};
use rust_xlsxwriter::{Format, Workbook};
use std::path::Path;

/// 数据行上限（表头占一行）
pub const MAX_DATA_ROWS: usize = 1_048_575;
const MAX_CELL_CHARS: usize = 32_767;
/// f64 能精确表示的最大整数：2^53
const MAX_EXACT_INT: i64 = 1 << 53;

pub fn sheet_name(raw: &str) -> String {
    let cleaned: String = raw.chars().map(|c| if "[]:*?/\\".contains(c) { '_' } else { c }).take(31).collect();
    let cleaned = cleaned.trim_matches('\'').to_string(); // 不能以单引号开头或结尾
    if cleaned.trim().is_empty() { "Sheet1".into() } else { cleaned }
}

fn clip(s: &str) -> String {
    if s.chars().count() <= MAX_CELL_CHARS { s.to_string() } else { s.chars().take(MAX_CELL_CHARS).collect() }
}

/// 返回写入的数据行数。
pub fn write_xlsx<'a>(path: &Path, sheet: &str, cols: &[Column], rows: impl Iterator<Item = &'a Vec<Value>>) -> Result<usize, String> {
    let mut wb = Workbook::new();
    let ws = wb.add_worksheet();
    ws.set_name(sheet_name(sheet)).map_err(|e| e.to_string())?;
    let bold = Format::new().set_bold();
    for (c, col) in cols.iter().enumerate() {
        ws.write_string_with_format(0, c as u16, clip(&col.name), &bold).map_err(|e| e.to_string())?;
    }
    ws.set_freeze_panes(1, 0).map_err(|e| e.to_string())?;
    let mut n = 0usize;
    for r in rows {
        if n >= MAX_DATA_ROWS {
            return Err(sqlkit::errcode::coded(format!("结果超过 Excel 的行数上限（{MAX_DATA_ROWS} 行），请改用 CSV 导出"), "err.xlsx_limit", &[&MAX_DATA_ROWS.to_string()]));
        }
        n += 1;
        for (c, v) in r.iter().enumerate() {
            let (row, col) = (n as u32, c as u16);
            match v {
                Value::Null => continue,
                Value::Bool(b) => ws.write_boolean(row, col, *b).map(|_| ()),
                Value::Int(i) if i.abs() <= MAX_EXACT_INT => ws.write_number(row, col, *i as f64).map(|_| ()),
                Value::Int(i) => ws.write_string(row, col, i.to_string()).map(|_| ()), // 超过 2^53 会丢精度，按文本写
                Value::Float(f) if f.is_finite() => ws.write_number(row, col, *f).map(|_| ()),
                Value::Float(_) => continue,
                other => ws.write_string(row, col, clip(&crate::export::plain_full(other))).map(|_| ()),
            }
            .map_err(|e| e.to_string())?;
        }
    }
    // 单位是像素（库文档推荐 300 左右）；原来传 60 把每一列都卡在 60 像素
    ws.set_autofit_max_width(400);
    ws.autofit();
    wb.save(path).map_err(|e| e.to_string())?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    fn cols() -> Vec<Column> {
        ["id", "name", "ok", "score"].iter().map(|n| Column { name: n.to_string(), type_name: String::new() }).collect()
    }

    fn read_entry(path: &Path, name: &str) -> String {
        let mut z = zip::ZipArchive::new(std::fs::File::open(path).unwrap()).unwrap();
        let mut s = String::new();
        z.by_name(name).unwrap().read_to_string(&mut s).unwrap();
        s
    }

    #[test]
    fn sheet_names_obey_excels_rules() {
        assert_eq!(sheet_name("a/b:c*d?e[f]g\\h"), "a_b_c_d_e_f_g_h");
        assert_eq!(sheet_name(&"x".repeat(50)).chars().count(), 31);
        assert_eq!(sheet_name(""), "Sheet1");
        assert_eq!(sheet_name("'quoted'"), "quoted");
        assert_eq!(sheet_name("订单 2026"), "订单 2026");
    }

    #[test]
    fn writes_a_valid_workbook_with_typed_cells() {
        let p = std::env::temp_dir().join(format!("dbboy-xlsx-{}.xlsx", std::process::id()));
        let rows = vec![
            vec![Value::Int(42), Value::Text("Ada".into()), Value::Bool(true), Value::Float(9.5)],
            vec![Value::Int(i64::MAX), Value::Text("=SUM(A1)".into()), Value::Null, Value::Float(f64::NAN)],
        ];
        let n = write_xlsx(&p, "订单", &cols(), rows.iter()).unwrap();
        assert_eq!(n, 2);
        let sheet = read_entry(&p, "xl/worksheets/sheet1.xml");
        assert!(sheet.contains("<v>42</v>"), "整数要写成数字单元格");
        assert!(sheet.contains("<v>9.5</v>"));
        assert!(sheet.contains("t=\"b\""), "布尔要写成布尔单元格");
        let strings = read_entry(&p, "xl/sharedStrings.xml");
        assert!(strings.contains("Ada") && strings.contains("id") && strings.contains("score"), "表头与文本");
        assert!(strings.contains("9223372036854775807"), "超过 2^53 的整数必须按文本写，不能丢精度");
        assert!(strings.contains("=SUM(A1)"), "以 = 开头的文本是字符串，不能被当成公式执行");
        assert!(!sheet.contains("<f>"), "不能出现公式");
        assert!(read_entry(&p, "xl/workbook.xml").contains("订单"));
        let _ = std::fs::remove_file(p);
    }

    /// 为什么测：自动列宽的单位是像素，原来传的 60 被当成了 60 个字符，结果每一列最宽只有 60 像素（约 8 个字符），
    /// 导出的表里稍长的文字全被截断。
    #[test]
    fn autofit_widths_are_not_capped_at_a_few_characters() {
        let p = std::env::temp_dir().join(format!("dbboy-xlsx-width-{}.xlsx", std::process::id()));
        let rows = vec![vec![Value::Int(1), Value::Text("a fairly long customer name 123".into()), Value::Null, Value::Null]];
        write_xlsx(&p, "s", &cols(), rows.iter()).unwrap();
        let sheet = read_entry(&p, "xl/worksheets/sheet1.xml");
        let col = sheet.split("<col ").find(|c| c.starts_with("min=\"2\"")).expect("第二列要有列宽设置");
        let width: f64 = col.split("width=\"").nth(1).and_then(|w| w.split('"').next()).and_then(|w| w.parse().ok()).expect("要有 width");
        assert!(width >= 20.0, "30 个字符的文本，列宽（字符单位）至少该有 20，实际 {width}");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn over_long_cells_are_clipped_to_the_excel_limit() {
        let p = std::env::temp_dir().join(format!("dbboy-xlsx-long-{}.xlsx", std::process::id()));
        let rows = vec![vec![Value::Int(1), Value::Text("x".repeat(40_000).into()), Value::Null, Value::Null]];
        write_xlsx(&p, "s", &cols(), rows.iter()).unwrap();
        let strings = read_entry(&p, "xl/sharedStrings.xml");
        assert!(strings.contains(&"x".repeat(MAX_CELL_CHARS)) && !strings.contains(&"x".repeat(MAX_CELL_CHARS + 1)));
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn exceeding_the_row_limit_is_an_error_not_a_corrupt_file() {
        let p = std::env::temp_dir().join(format!("dbboy-xlsx-big-{}.xlsx", std::process::id()));
        let _ = std::fs::remove_file(&p);
        let row = vec![Value::Null, Value::Null, Value::Null, Value::Null];
        let it = std::iter::repeat(&row).take(MAX_DATA_ROWS + 1);
        let e = write_xlsx(&p, "s", &cols(), it).unwrap_err();
        assert!(e.contains("CSV"), "{e}");
        assert!(!p.exists(), "出错时不能留下半截文件");
    }
    /// 为什么测：`Value::display()` 对二进制只留前 32 字节（给网格看的），xlsx 导出直接用它，BLOB 列会被截成 `0x… (40 B)`。
    #[test]
    fn blobs_are_written_as_full_hex() {
        let p = std::env::temp_dir().join(format!("dbboy-xlsx-blob-{}.xlsx", std::process::id()));
        let big: Vec<u8> = (0..40u8).collect();
        let rows = vec![vec![Value::Int(1), Value::Bytes(big.into()), Value::Null, Value::Null]];
        write_xlsx(&p, "s", &cols(), rows.iter()).unwrap();
        let strings = read_entry(&p, "xl/sharedStrings.xml");
        assert!(strings.contains("0x000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f2021222324252627"), "{strings}");
        let _ = std::fs::remove_file(p);
    }
}
