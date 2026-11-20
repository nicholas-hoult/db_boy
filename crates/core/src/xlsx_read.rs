//! Excel 导入：读 .xlsx / .xls / .xlsm / .xlsb / .ods 的一个工作表，转成和 CSV 导入同一种的表（calamine）。
//!
//! 为什么单独测：单元格在 Excel 里是有类型的，转成文本时每一种都有坑——
//! 整数存成浮点（`5` 读出来是 `5.0`，不转回整数导入后整列变成小数）、日期是「自 1900 年起的天数」
//! （转错就是日期整体偏几年或差一天）、纯时间 / 时长（`36:00:00` 不能变成 1900-01-01）、
//! 公式错误值（`#N/A` 不能当文字导入）。无 UI 依赖。

use calamine::{open_workbook_auto, Data, ExcelDateTime, Reader};
use sqlkit::csvimport::{table_from_grid, CsvTable};
use std::path::Path;

/// 这个扩展名是不是电子表格文件（不分大小写）
pub fn is_spreadsheet(path: &Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "xlsx" | "xlsm" | "xls" | "xlsb" | "ods")
}

fn fmt_float(f: f64) -> String {
    if !f.is_finite() {
        return String::new();
    }
    // Excel 把整数也存成浮点（5 读出来是 5.0）。整数值一律按整数写：不带小数点，也不会出现 `-0`
    // （Rust 的 `{}` 会把 -0.0 打印成 "-0"，导入后成了一个奇怪的文本）
    if f.fract() == 0.0 && f.abs() < 1e15 { format!("{}", f as i64) } else { format!("{f}") }
}

/// 时长 / 一天内的时刻：`days` 是以天为单位的数值（1.5 = 36 小时）。小时可以超过 24。
fn fmt_clock(days: f64) -> String {
    let secs = (days * 86_400.0).round() as i64;
    let (sign, secs) = if secs < 0 { ("-", -secs) } else { ("", secs) };
    format!("{sign}{:02}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60)
}

fn fmt_datetime(dt: &ExcelDateTime) -> String {
    let v = dt.as_f64();
    if dt.is_duration() {
        return fmt_clock(v);
    }
    // 只有时间没有日期的单元格（0.5 = 12:00）：不能显示成 1900-01-00
    if (0.0..1.0).contains(&v) {
        return fmt_clock(v);
    }
    let (y, mo, d, h, mi, s, ms) = dt.to_ymd_hms_milli();
    match (h, mi, s, ms) {
        (0, 0, 0, 0) => format!("{y:04}-{mo:02}-{d:02}"),
        (_, _, _, 0) => format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}"),
        _ => format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02}.{ms:03}"),
    }
}

/// 单元格 → 导入用的文本。空单元格和公式错误值都返回空串（导入时就是 NULL）。
pub fn cell_text(c: &Data) -> String {
    match c {
        Data::Empty | Data::Error(_) => String::new(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => fmt_float(*f),
        Data::String(s) => s.clone(),
        Data::Bool(b) => b.to_string(),
        Data::DateTime(dt) => fmt_datetime(dt),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
    }
}

/// 工作簿里所有工作表的名字（按文件里的顺序）
pub fn sheet_names(path: &Path) -> Result<Vec<String>, String> {
    let wb = open_workbook_auto(path).map_err(|e| e.to_string())?;
    Ok(wb.sheet_names())
}

/// 读一个工作表。返回 (表, 公式错误值单元格的个数)。第一行当表头。
pub fn read_sheet(path: &Path, sheet: &str) -> Result<(CsvTable, usize), String> {
    let mut wb = open_workbook_auto(path).map_err(|e| e.to_string())?;
    let range = wb.worksheet_range(sheet).map_err(|e| e.to_string())?;
    let mut errors = 0usize;
    let mut grid: Vec<Vec<String>> = Vec::with_capacity(range.height());
    for row in range.rows() {
        let mut out = Vec::with_capacity(row.len());
        for c in row {
            if matches!(c, Data::Error(_)) {
                errors += 1;
            }
            out.push(cell_text(c));
        }
        grid.push(out);
    }
    Ok((table_from_grid(grid)?, errors))
}

#[cfg(test)]
mod tests {
    use super::*;
    use calamine::{CellErrorType, ExcelDateTimeType};
    use rust_xlsxwriter::{ExcelDateTime as XlDate, Format, Workbook};

    fn dt(v: f64) -> Data {
        Data::DateTime(ExcelDateTime::new(v, ExcelDateTimeType::DateTime, false))
    }

    #[test]
    fn integers_stored_as_floats_become_integers_again() {
        assert_eq!(cell_text(&Data::Float(5.0)), "5");
        assert_eq!(cell_text(&Data::Float(-12.0)), "-12");
        assert_eq!(cell_text(&Data::Float(-0.0)), "0");
        assert_eq!(cell_text(&Data::Int(7)), "7");
        assert_eq!(cell_text(&Data::Float(90.5)), "90.5");
        assert_eq!(cell_text(&Data::Float(0.1)), "0.1");
    }

    #[test]
    fn non_finite_and_huge_floats_do_not_become_garbage() {
        assert_eq!(cell_text(&Data::Float(f64::NAN)), "");
        assert_eq!(cell_text(&Data::Float(f64::INFINITY)), "");
        // 超过 1e15 的整数值浮点不强转 i64（精度本来就没了），按浮点写
        assert!(cell_text(&Data::Float(1.0e20)).starts_with("1000000000000000"), "{}", cell_text(&Data::Float(1.0e20)));
    }

    #[test]
    fn empty_and_error_cells_are_empty_text() {
        assert_eq!(cell_text(&Data::Empty), "");
        assert_eq!(cell_text(&Data::Error(CellErrorType::NA)), "");
        assert_eq!(cell_text(&Data::Error(CellErrorType::Div0)), "");
    }

    #[test]
    fn strings_and_bools_pass_through() {
        assert_eq!(cell_text(&Data::String("a,b".into())), "a,b");
        assert_eq!(cell_text(&Data::Bool(true)), "true");
        assert_eq!(cell_text(&Data::Bool(false)), "false");
        assert_eq!(cell_text(&Data::DateTimeIso("2026-11-20T08:30:00".into())), "2026-11-20T08:30:00");
    }

    #[test]
    fn dates_and_datetimes_use_the_right_serial_epoch() {
        assert_eq!(cell_text(&dt(45943.0)), "2025-10-13");
        assert_eq!(cell_text(&dt(45943.541)), "2025-10-13 12:59:02.400");
        assert_eq!(cell_text(&dt(45943.5)), "2025-10-13 12:00:00");
        // 1904 日期系统（老 Mac 版 Excel）：同一个序列号差 1462 天
        let d1904 = Data::DateTime(ExcelDateTime::new(45943.0 - 1462.0, ExcelDateTimeType::DateTime, true));
        assert_eq!(cell_text(&d1904), "2025-10-13");
    }

    #[test]
    fn time_only_and_durations_are_clock_text_not_dates() {
        assert_eq!(cell_text(&dt(0.5)), "12:00:00");
        assert_eq!(cell_text(&dt(0.75)), "18:00:00");
        let dur = |v: f64| Data::DateTime(ExcelDateTime::new(v, ExcelDateTimeType::TimeDelta, false));
        assert_eq!(cell_text(&dur(1.5)), "36:00:00");
        assert_eq!(cell_text(&dur(0.0625)), "01:30:00");
        assert_eq!(cell_text(&dur(-0.5)), "-12:00:00");
    }

    #[test]
    fn spreadsheet_extensions_are_recognised_case_insensitively() {
        for ok in ["a.xlsx", "a.XLSX", "b.xls", "c.xlsm", "d.xlsb", "e.ods"] {
            assert!(is_spreadsheet(Path::new(ok)), "{ok}");
        }
        for no in ["a.csv", "a.json", "a", "a.xlsx.bak", "a.txt"] {
            assert!(!is_spreadsheet(Path::new(no)), "{no}");
        }
    }

    /// 真实文件往返：用 rust_xlsxwriter 写一个真正的 .xlsx，再用 calamine 读回来
    fn temp_file(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("dbboy_xlsx_{}_{}", std::process::id(), name))
    }

    fn write_sample(path: &Path) {
        let mut wb = Workbook::new();
        let date = Format::new().set_num_format("yyyy-mm-dd");
        let stamp = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");
        let ws = wb.add_worksheet();
        ws.set_name("数据").unwrap();
        for (c, h) in ["id", "name", "name", "", "score", "joined", "active", "at"].iter().enumerate() {
            if !h.is_empty() {
                ws.write_string(0, c as u16, *h).unwrap();
            }
        }
        // 第 2 行
        ws.write_number(1, 0, 1).unwrap();
        ws.write_string(1, 1, "alice").unwrap();
        ws.write_string(1, 2, "a2").unwrap();
        ws.write_string(1, 3, "d").unwrap();
        ws.write_number(1, 4, 90.5).unwrap();
        ws.write_datetime_with_format(1, 5, XlDate::from_ymd(2026, 11, 20).unwrap(), &date).unwrap();
        ws.write_boolean(1, 6, true).unwrap();
        ws.write_datetime_with_format(1, 7, XlDate::from_ymd(2026, 11, 20).unwrap().and_hms(8, 30, 15).unwrap(), &stamp).unwrap();
        // 第 3 行（有空单元格）
        ws.write_number(2, 0, 2).unwrap();
        ws.write_string(2, 1, "it's \"bob\", ok").unwrap();
        ws.write_number(2, 4, 7).unwrap();
        ws.write_datetime_with_format(2, 5, XlDate::from_ymd(2026, 1, 2).unwrap(), &date).unwrap();
        ws.write_boolean(2, 6, false).unwrap();
        // 第 4 行整行空，第 5 行还有数据：空行要被丢掉
        ws.write_number(4, 0, 3).unwrap();
        ws.write_string(4, 1, "carol").unwrap();
        let other = wb.add_worksheet();
        other.set_name("Other").unwrap();
        other.write_string(0, 0, "x").unwrap();
        other.write_number(1, 0, 42).unwrap();
        wb.save(path).unwrap();
    }

    #[test]
    fn real_xlsx_round_trip() {
        let path = temp_file("sample.xlsx");
        write_sample(&path);
        assert_eq!(sheet_names(&path).unwrap(), vec!["数据".to_string(), "Other".to_string()]);
        let (t, errors) = read_sheet(&path, "数据").unwrap();
        assert_eq!(errors, 0);
        assert_eq!(t.header, ["id", "name", "name_2", "col4", "score", "joined", "active", "at"]);
        assert_eq!(t.rows.len(), 3, "{:?}", t.rows);
        assert_eq!(t.rows[0], ["1", "alice", "a2", "d", "90.5", "2026-11-20", "true", "2026-11-20 08:30:15"]);
        assert_eq!(t.rows[1], ["2", "it's \"bob\", ok", "", "", "7", "2026-01-02", "false", ""]);
        assert_eq!(t.rows[2], ["3", "carol", "", "", "", "", "", ""]);
        // 第二个工作表
        let (o, _) = read_sheet(&path, "Other").unwrap();
        assert_eq!((o.header, o.rows), (vec!["x".to_string()], vec![vec!["42".to_string()]]));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn unknown_sheet_and_garbage_files_are_errors_not_panics() {
        let path = temp_file("missing_sheet.xlsx");
        write_sample(&path);
        assert!(read_sheet(&path, "不存在").is_err());
        let _ = std::fs::remove_file(&path);
        let bad = temp_file("bad.xlsx");
        std::fs::write(&bad, b"this is not a spreadsheet").unwrap();
        assert!(sheet_names(&bad).is_err());
        assert!(read_sheet(&bad, "Sheet1").is_err());
        let _ = std::fs::remove_file(&bad);
        assert!(sheet_names(Path::new("/nonexistent/none.xlsx")).is_err());
    }
}
