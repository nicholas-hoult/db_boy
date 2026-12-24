//! CSV / TSV 导入：解析、类型推断、生成批量 INSERT。
//!
//! 为什么单独测：导入是写库操作。引号内的逗号/换行被切开会导致列错位并写入错误数据；
//! 类型推断过激（把 007 当整数）会丢前导零；INSERT 转义错了会注入或写坏数据。

use crate::Dialect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsvTable {
    pub header: Vec<String>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Inferred {
    Int,
    Float,
    Bool,
    Text,
}

pub fn detect_delimiter(text: &str) -> char {
    let first = text.trim_start_matches('\u{feff}').lines().next().unwrap_or("");
    let mut best = (',', 0usize);
    let mut in_q = false;
    let mut counts = [0usize; 4];
    for ch in first.chars() {
        match ch {
            '"' => in_q = !in_q,
            ',' if !in_q => counts[0] += 1,
            '\t' if !in_q => counts[1] += 1,
            ';' if !in_q => counts[2] += 1,
            '|' if !in_q => counts[3] += 1,
            _ => {}
        }
    }
    for (i, d) in [',', '\t', ';', '|'].into_iter().enumerate() {
        if counts[i] > best.1 {
            best = (d, counts[i]);
        }
    }
    best.0
}

pub fn parse_csv(text: &str, delim: char) -> Result<CsvTable, String> {
    let text = text.trim_start_matches('\u{feff}');
    if text.trim().is_empty() {
        return Err(crate::errcode::coded("文件是空的", "err.file_empty", &[]));
    }
    let mut records: Vec<Vec<String>> = vec![];
    let mut field = String::new();
    let mut rec: Vec<String> = vec![];
    let mut in_q = false;
    let mut was_quoted = false;
    let mut chars = text.chars().peekable();
    let push_rec = |rec: &mut Vec<String>, field: &mut String, quoted: bool, records: &mut Vec<Vec<String>>| {
        rec.push(std::mem::take(field));
        // 空行（只有一个空字段且没引号）先记成空 Vec：它是不是数据行，要等知道表头宽度再定
        if rec.len() == 1 && rec[0].is_empty() && !quoted {
            rec.clear();
        }
        records.push(std::mem::take(rec));
    };
    while let Some(c) = chars.next() {
        if in_q {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    field.push('"');
                    chars.next();
                } else {
                    in_q = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() => {
                in_q = true;
                was_quoted = true;
            }
            c if c == delim => {
                rec.push(std::mem::take(&mut field));
                was_quoted = true; // 有分隔符就不是空行
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                push_rec(&mut rec, &mut field, was_quoted, &mut records);
                was_quoted = false;
            }
            '\n' => {
                push_rec(&mut rec, &mut field, was_quoted, &mut records);
                was_quoted = false;
            }
            c => field.push(c),
        }
    }
    if in_q {
        return Err(crate::errcode::coded("引号没有闭合", "err.csv_quote", &[]));
    }
    if !field.is_empty() || !rec.is_empty() {
        push_rec(&mut rec, &mut field, was_quoted, &mut records);
    }
    // 表头前的空行跳过
    let mut it = records.into_iter().skip_while(Vec::is_empty);
    // 和 Excel 导入一样规范化表头（#1，12-14 按推荐默认）：空白 / 重名表头原样拿去建表会报错
    let header = normalize_header(&it.next().ok_or_else(|| crate::errcode::coded("没有表头", "err.csv_no_header", &[]))?);
    let n = header.len();
    // 多列表里的空行是分隔空行，跳过；单列表里空行就是「这一行的值为空」，和多列的 `,,` 一样保留成一行
    let mut rows: Vec<Vec<String>> = it.filter(|r| n == 1 || !r.is_empty()).collect();
    // 文件末尾的空行是多出来的换行，不算数据行
    while rows.last().is_some_and(Vec::is_empty) {
        rows.pop();
    }
    let rows = rows
        .into_iter()
        .map(|mut r| {
            if r.len() < n {
                r.resize(n, String::new());
            }
            r
        })
        .collect();
    Ok(CsvTable { header, rows })
}

/// 表头规范化（Excel 表头常有空白和重名，原样拿去 CREATE TABLE 会报错）：
/// 去首尾空白；空名按位置叫 `col{n}`（从 1 起）；重名（不分大小写，数据库列名不区分）依次加 `_2`、`_3`……
/// 生成的名字不会和表里任何一个明写的表头撞车。
pub fn normalize_header(raw: &[String]) -> Vec<String> {
    use std::collections::HashSet;
    let trimmed: Vec<String> = raw.iter().map(|h| h.trim().to_string()).collect();
    // 明写的名字：生成的名字（重名加后缀、空名叫 colN）都要避开它们
    let explicit: HashSet<String> = trimmed.iter().filter(|h| !h.is_empty()).map(|h| h.to_lowercase()).collect();
    let mut used: HashSet<String> = HashSet::new();
    trimmed
        .into_iter()
        .enumerate()
        .map(|(i, h)| {
            let blank = h.is_empty();
            let base = if blank { format!("col{}", i + 1) } else { h };
            let free = |n: &str, used: &HashSet<String>| !used.contains(&n.to_lowercase()) && (!blank_or_dup(n, &base, blank) || !explicit.contains(&n.to_lowercase()));
            // 第一次出现的明写名字直接用；空名先试 colN；撞了就加 _2、_3……
            let mut name = base.clone();
            let mut n = 2;
            while !free(&name, &used) {
                name = format!("{base}_{n}");
                n += 1;
            }
            used.insert(name.to_lowercase());
            name
        })
        .collect()
}

/// 这个候选名是不是「生成出来的」（空名生成的 colN，或重名加了后缀的）。明写且第一次出现的名字不算，它有权占用自己的名字。
fn blank_or_dup(candidate: &str, base: &str, blank: bool) -> bool {
    blank || candidate != base
}

/// 工作表网格（第一行是表头）→ 导入表。丢掉整行都是空的行（Excel 里常见的分隔空行）和右侧整列都是空的列；
/// 数据行补齐 / 截到表头宽度。
pub fn table_from_grid(grid: Vec<Vec<String>>) -> Result<CsvTable, String> {
    let blank = |r: &Vec<String>| r.iter().all(|c| c.trim().is_empty());
    let mut rows: Vec<Vec<String>> = grid.into_iter().filter(|r| !blank(r)).collect();
    if rows.is_empty() {
        return Err(crate::errcode::coded("工作表是空的", "err.sheet_empty", &[]));
    }
    // 右侧整列为空的列（表头和数据都空）不要
    let mut width = rows.iter().map(Vec::len).max().unwrap_or(0);
    while width > 0 && rows.iter().all(|r| r.get(width - 1).map(|c| c.trim().is_empty()).unwrap_or(true)) {
        width -= 1;
    }
    if width == 0 {
        return Err(crate::errcode::coded("工作表是空的", "err.sheet_empty", &[]));
    }
    for r in &mut rows {
        r.resize(width, String::new());
    }
    let mut it = rows.into_iter();
    let header = normalize_header(&it.next().unwrap_or_default());
    Ok(CsvTable { header, rows: it.collect() })
}

/// JSON 导入：顶层是对象数组（或 JSON Lines）。列 = 所有对象出现过的键（按首次出现顺序），
/// 缺失的键留空（导入时即 NULL）；嵌套对象/数组保留为 JSON 文本。
pub fn parse_json_rows(text: &str) -> Result<CsvTable, String> {
    use serde_json::Value as J;
    let t = text.trim_start_matches('\u{feff}').trim();
    if t.is_empty() {
        return Err(crate::errcode::coded("文件是空的", "err.file_empty", &[]));
    }
    let items: Vec<J> = match serde_json::from_str::<J>(t) {
        Ok(J::Array(a)) => a,
        Ok(J::Object(o)) => vec![J::Object(o)],
        Ok(_) => return Err(crate::errcode::coded("JSON 顶层必须是对象数组", "err.json_top", &[])),
        // 不是单个 JSON 文档：按 JSON Lines 逐行解析
        Err(_) => t.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str::<J>(l).map_err(|e| crate::errcode::coded(format!("无法解析：{e}"), "err.json_parse", &[&e.to_string()]))).collect::<Result<_, _>>()?,
    };
    let mut header: Vec<String> = vec![];
    for it in &items {
        let J::Object(o) = it else { return Err(crate::errcode::coded("数组里的每一项都必须是对象", "err.json_item", &[])) };
        for k in o.keys() {
            if !header.contains(k) {
                header.push(k.clone());
            }
        }
    }
    if header.is_empty() {
        return Err(crate::errcode::coded("没有找到任何字段", "err.json_no_fields", &[]));
    }
    let cell = |v: Option<&J>| match v {
        None | Some(J::Null) => String::new(),
        Some(J::String(s)) => s.clone(),
        Some(J::Bool(b)) => b.to_string(),
        Some(J::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    };
    let rows = items.iter().map(|it| header.iter().map(|k| cell(it.get(k))).collect()).collect();
    Ok(CsvTable { header, rows })
}

fn looks_int(v: &str) -> bool {
    let d = v.strip_prefix('-').unwrap_or(v);
    !d.is_empty() && d.chars().all(|c| c.is_ascii_digit()) && (d.len() == 1 || !d.starts_with('0')) && v.parse::<i64>().is_ok()
}

fn looks_float(v: &str) -> bool {
    let d = v.strip_prefix('-').unwrap_or(v);
    !d.is_empty()
        && d.chars().all(|c| c.is_ascii_digit() || matches!(c, '.' | 'e' | 'E' | '+' | '-'))
        && d.chars().any(|c| c.is_ascii_digit())
        && !(d.len() > 1 && d.starts_with('0') && !d.starts_with("0."))
        && v.parse::<f64>().map(|f| f.is_finite()).unwrap_or(false)
}

pub fn infer_types(t: &CsvTable) -> Vec<Inferred> {
    (0..t.header.len())
        .map(|c| {
            let vals: Vec<&str> = t.rows.iter().filter_map(|r| r.get(c)).map(|s| s.trim()).filter(|s| !s.is_empty()).collect();
            if vals.is_empty() {
                Inferred::Text
            } else if vals.iter().all(|v| looks_int(v)) {
                Inferred::Int
            } else if vals.iter().all(|v| looks_int(v) || looks_float(v)) {
                Inferred::Float
            } else if vals.iter().all(|v| v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("false")) {
                Inferred::Bool
            } else {
                Inferred::Text
            }
        })
        .collect()
}

fn lit(d: Dialect, v: &str, ty: Inferred) -> String {
    use crate::dml::{Lit, literal};
    let t = v.trim();
    // 类型推断把只有空白的单元格当缺失值跳过，这里也要按 NULL 写：否则数字 / 布尔列会收到 `'  '` 而整批插入失败。
    // 文本列的空白是真实内容，原样保留
    if v.is_empty() || (t.is_empty() && ty != Inferred::Text) {
        return "NULL".into();
    }
    match ty {
        Inferred::Int if looks_int(t) => t.to_string(),
        Inferred::Float if looks_int(t) || looks_float(t) => t.to_string(),
        Inferred::Bool if t.eq_ignore_ascii_case("true") => "TRUE".into(),
        Inferred::Bool if t.eq_ignore_ascii_case("false") => "FALSE".into(),
        _ => literal(d, &Lit::Text(v.to_string())),
    }
}

/// 按推断类型生成 `CREATE TABLE IF NOT EXISTS`（各方言选各自常用的类型名）。
pub fn create_table_sql(d: Dialect, table: &str, header: &[String], types: &[Inferred]) -> String {
    let ty = |t: Inferred| match (t, d) {
        (Inferred::Int, Dialect::Sqlite) => "INTEGER",
        (Inferred::Int, _) => "BIGINT",
        (Inferred::Float, Dialect::Postgres | Dialect::ClickHouse) => "DOUBLE PRECISION",
        (Inferred::Float, Dialect::Mysql) => "DOUBLE",
        (Inferred::Float, Dialect::Sqlite) => "REAL",
        (Inferred::Bool, Dialect::Postgres | Dialect::ClickHouse) => "BOOLEAN",
        (Inferred::Bool, Dialect::Mysql) => "TINYINT(1)",
        (Inferred::Bool, Dialect::Sqlite) => "INTEGER",
        (Inferred::Text, _) => "TEXT",
    };
    let cols: Vec<String> = header.iter().zip(types).map(|(n, t)| format!("  {} {}", d.quote_ident(n), ty(*t))).collect();
    format!("CREATE TABLE IF NOT EXISTS {} (\n{}\n)", d.quote_ident(table), cols.join(",\n"))
}

/// `mapping`: (目标列名, 源列下标, 类型)。每 `batch` 行生成一条多值 INSERT；空串按 NULL 处理。
pub fn build_inserts(d: Dialect, table: &str, mapping: &[(String, usize, Inferred)], rows: &[Vec<String>], batch: usize) -> Vec<String> {
    let cols = mapping.iter().map(|(n, _, _)| d.quote_ident(n)).collect::<Vec<_>>().join(", ");
    rows.chunks(batch.max(1))
        .map(|chunk| {
            let vals = chunk
                .iter()
                .map(|r| format!("({})", mapping.iter().map(|(_, i, ty)| lit(d, r.get(*i).map(String::as_str).unwrap_or(""), *ty)).collect::<Vec<_>>().join(", ")))
                .collect::<Vec<_>>()
                .join(", ");
            format!("INSERT INTO {} ({cols}) VALUES {vals};", d.quote_ident(table))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quotes_commas_newlines_and_crlf() {
        let t = parse_csv("id,note\r\n1,\"a,b\"\r\n2,\"line1\nline2\"\r\n3,\"say \"\"hi\"\"\"\r\n", ',').unwrap();
        assert_eq!(t.header, ["id", "note"]);
        assert_eq!(t.rows, vec![vec!["1", "a,b"], vec!["2", "line1\nline2"], vec!["3", "say \"hi\""]]);
    }

    #[test]
    fn bom_and_trailing_newline_and_ragged_rows() {
        let t = parse_csv("\u{feff}a,b\n1,2\n3\n", ',').unwrap();
        assert_eq!(t.header, ["a", "b"]);
        assert_eq!(t.rows, vec![vec!["1", "2"], vec!["3", ""]]); // 短行补空
    }

    #[test]
    fn unterminated_quote_is_an_error() {
        assert!(parse_csv("a,b\n1,\"oops\n", ',').is_err());
        assert!(parse_csv("", ',').is_err());
    }

    #[test]
    fn delimiter_detection() {
        assert_eq!(detect_delimiter("a,b,c\n1,2,3"), ',');
        assert_eq!(detect_delimiter("a\tb\tc\n1\t2\t3"), '\t');
        assert_eq!(detect_delimiter("a;b;c\n1;2;3"), ';');
        assert_eq!(detect_delimiter("single\nvalue"), ',');
    }

    #[test]
    fn type_inference_is_conservative() {
        let t = parse_csv("i,f,b,t,z,e\n1,1.5,true,x,007,\n-2,2,false,y,008,\n", ',').unwrap();
        assert_eq!(infer_types(&t), [Inferred::Int, Inferred::Float, Inferred::Bool, Inferred::Text, Inferred::Text, Inferred::Text]);
    }

    #[test]
    fn mixed_int_and_float_becomes_float_but_int_and_text_becomes_text() {
        let t = parse_csv("a,b\n1,1\n2.5,x\n", ',').unwrap();
        assert_eq!(infer_types(&t), [Inferred::Float, Inferred::Text]);
    }

    #[test]
    fn builds_batched_multi_row_inserts() {
        let rows = vec![vec!["1".to_string(), "it's".to_string()], vec!["2".to_string(), String::new()], vec!["3".to_string(), "c".to_string()]];
        let m = vec![("id".to_string(), 0, Inferred::Int), ("name".to_string(), 1, Inferred::Text)];
        let out = build_inserts(Dialect::Postgres, "t", &m, &rows, 2);
        assert_eq!(out, vec!["INSERT INTO \"t\" (\"id\", \"name\") VALUES (1, 'it''s'), (2, NULL);", "INSERT INTO \"t\" (\"id\", \"name\") VALUES (3, 'c');"]);
    }

    #[test]
    fn mapping_can_skip_and_reorder_source_columns() {
        let rows = vec![vec!["a".to_string(), "1".to_string(), "x".to_string()]];
        let m = vec![("n".to_string(), 1, Inferred::Int), ("s".to_string(), 0, Inferred::Text)];
        assert_eq!(build_inserts(Dialect::Mysql, "t", &m, &rows, 100), vec!["INSERT INTO `t` (`n`, `s`) VALUES (1, 'a');"]);
    }

    #[test]
    fn create_table_uses_dialect_types() {
        let h = vec!["id".to_string(), "price".to_string(), "ok".to_string(), "name".to_string()];
        let t = [Inferred::Int, Inferred::Float, Inferred::Bool, Inferred::Text];
        assert_eq!(create_table_sql(Dialect::Postgres, "t", &h, &t), "CREATE TABLE IF NOT EXISTS \"t\" (\n  \"id\" BIGINT,\n  \"price\" DOUBLE PRECISION,\n  \"ok\" BOOLEAN,\n  \"name\" TEXT\n)");
        assert!(create_table_sql(Dialect::Mysql, "t", &h, &t).contains("`ok` TINYINT(1)"));
        assert!(create_table_sql(Dialect::Sqlite, "t", &h, &t).contains("\"price\" REAL"));
    }

    #[test]
    fn json_array_of_objects_becomes_a_table_with_union_of_keys() {
        let t = parse_json_rows(r#"[{"id":1,"name":"Ada","tags":["a","b"]},{"id":2,"extra":true},{"id":3,"name":null}]"#).unwrap();
        assert_eq!(t.header, ["id", "name", "tags", "extra"]);
        assert_eq!(t.rows[0], ["1", "Ada", "[\"a\",\"b\"]", ""]);
        assert_eq!(t.rows[1], ["2", "", "", "true"]);
        assert_eq!(t.rows[2][1], "", "null 变成空（导入时是 NULL）");
        assert_eq!(infer_types(&t)[0], Inferred::Int);
    }

    #[test]
    fn json_lines_and_single_object_are_accepted() {
        let t = parse_json_rows("{\"a\":1}\n{\"a\":2,\"b\":\"x\"}\n").unwrap();
        assert_eq!((t.header.clone(), t.rows.len()), (vec!["a".to_string(), "b".to_string()], 2));
        assert_eq!(parse_json_rows(r#"{"only":"one"}"#).unwrap().rows.len(), 1);
    }

    #[test]
    fn json_errors_are_clear() {
        assert!(parse_json_rows("").is_err());
        assert!(parse_json_rows("[1,2,3]").unwrap_err().contains("对象"));
        assert!(parse_json_rows("42").is_err());
        assert!(parse_json_rows("[{}]").is_err());
        assert!(parse_json_rows("{oops\n{also oops").is_err());
    }

    #[test]
    fn bad_numbers_fall_back_to_quoted_text_instead_of_breaking_sql() {
        let rows = vec![vec!["12abc".to_string()]];
        let m = vec![("n".to_string(), 0, Inferred::Int)];
        assert_eq!(build_inserts(Dialect::Sqlite, "t", &m, &rows, 10), vec!["INSERT INTO \"t\" (\"n\") VALUES ('12abc');"]);
    }

    /// 为什么测：推断类型时只有空白的单元格被当缺失值忽略，整列推成 INTEGER；生成 INSERT 时却写成 `'  '`，
    /// 用户导入时整批报「invalid input syntax for type bigint」，一行都进不去。
    #[test]
    fn whitespace_only_cells_in_typed_columns_become_null() {
        let t = parse_csv("n\n1\n  \n", ',').unwrap();
        assert_eq!(infer_types(&t), [Inferred::Int]);
        let m = vec![("n".to_string(), 0, Inferred::Int)];
        assert_eq!(build_inserts(Dialect::Postgres, "t", &m, &t.rows, 10), vec!["INSERT INTO \"t\" (\"n\") VALUES (1), (NULL);"]);
        // 文本列里的空白是内容，不变成 NULL
        let m = vec![("s".to_string(), 0, Inferred::Text)];
        assert_eq!(build_inserts(Dialect::Postgres, "t", &m, &[vec!["  ".to_string()]], 10), vec!["INSERT INTO \"t\" (\"s\") VALUES ('  ');"]);
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// 为什么测：单列 CSV 里某行的值为空，写出来就是一个空行；原来被当成空行整行跳过，
    /// 用户导入后少一行（那条空值记录没了），和多列 CSV 里 `,,` 行会导入成一行 NULL 不一致
    #[test]
    fn single_column_blank_line_is_a_null_row() {
        let t = parse_csv("n\n1\n\n2\n", ',').unwrap();
        assert_eq!(t.rows, vec![v(&["1"]), v(&[""]), v(&["2"])]);
        let t = parse_csv("n\r\n1\r\n\r\n2\r\n", ',').unwrap();
        assert_eq!(t.rows, vec![v(&["1"]), v(&[""]), v(&["2"])]);
        assert_eq!(infer_types(&t), [Inferred::Int]);
        let m = vec![("n".to_string(), 0, Inferred::Int)];
        assert_eq!(build_inserts(Dialect::Postgres, "t", &m, &t.rows, 10), vec!["INSERT INTO \"t\" (\"n\") VALUES (1), (NULL), (2);"]);
    }

    /// 为什么测：上面的修法不能让文件末尾的换行、表头前的空行、只有表头的文件多出空行
    #[test]
    fn single_column_trailing_and_leading_newlines_add_no_rows() {
        assert_eq!(parse_csv("n\n1\n", ',').unwrap().rows, vec![v(&["1"])]);
        assert_eq!(parse_csv("n\n1\n\n\n", ',').unwrap().rows, vec![v(&["1"])]);
        assert_eq!(parse_csv("n\r\n1\r\n\r\n", ',').unwrap().rows, vec![v(&["1"])]);
        assert!(parse_csv("n\n", ',').unwrap().rows.is_empty());
        assert!(parse_csv("n\n\n", ',').unwrap().rows.is_empty());
        let t = parse_csv("\n\nn\n1\n", ',').unwrap();
        assert_eq!((t.header, t.rows), (v(&["n"]), vec![v(&["1"])]));
        // 带引号的空值本来就是一行
        assert_eq!(parse_csv("n\n\"\"\n", ',').unwrap().rows, vec![v(&[""])]);
    }

    #[test]
    fn multi_column_blank_lines_are_still_skipped() {
        let t = parse_csv("a,b\n1,2\n\n,\n3,4\n", ',').unwrap();
        assert_eq!(t.rows, vec![v(&["1", "2"]), v(&["", ""]), v(&["3", "4"])]);
    }

    /// 为什么测：CSV 的表头原来原样返回，空白 / 重名表头拿去 CREATE TABLE 会报错（Excel 导入早就规范化了）。
    #[test]
    fn csv_headers_are_normalized_like_excel_ones() {
        let t = parse_csv("id,,name,Name, age \n1,2,3,4,5\n", ',').unwrap();
        assert_eq!(t.header, v(&["id", "col2", "name", "Name_2", "age"]));
        assert_eq!(t.rows, vec![v(&["1", "2", "3", "4", "5"])], "数据行不受影响");
    }

    #[test]
    fn csv_clean_headers_and_short_rows_are_unchanged() {
        let t = parse_csv("a,b,c\n1\n", ',').unwrap();
        assert_eq!(t.header, v(&["a", "b", "c"]));
        assert_eq!(t.rows, vec![v(&["1", "", ""])], "短行补齐到表头宽度");
    }

    #[test]
    fn csv_normalized_headers_make_a_valid_create_table() {
        let t = parse_csv("id,,id\n1,2,3\n", ',').unwrap();
        let sql = create_table_sql(Dialect::Sqlite, "t", &t.header, &[Inferred::Text, Inferred::Text, Inferred::Text]);
        for name in ["\"id\"", "\"col2\"", "\"id_2\""] {
            assert!(sql.contains(name), "{name} 应在建表语句里：{sql}");
        }
    }

    #[test]
    fn header_blank_names_become_positional() {
        assert_eq!(normalize_header(&v(&["id", "", "  ", "name"])), v(&["id", "col2", "col3", "name"]));
    }

    #[test]
    fn header_duplicates_are_numbered_case_insensitively() {
        assert_eq!(normalize_header(&v(&["name", "Name", "NAME", "age"])), v(&["name", "Name_2", "NAME_3", "age"]));
    }

    #[test]
    fn header_generated_names_never_collide_with_explicit_ones() {
        // 重名生成的 name_2 不能和后面明写的 name_2 撞
        assert_eq!(normalize_header(&v(&["name", "name", "name_2"])), v(&["name", "name_3", "name_2"]));
        // 空名生成的 col2 不能和明写的 col2 撞
        assert_eq!(normalize_header(&v(&["a", "", "col2"])), v(&["a", "col2_2", "col2"]));
    }

    #[test]
    fn header_is_trimmed() {
        assert_eq!(normalize_header(&v(&[" id ", "\tname"])), v(&["id", "name"]));
    }

    #[test]
    fn grid_drops_blank_rows_and_trailing_blank_columns() {
        let g = vec![v(&["id", "name", "", ""]), v(&["1", "a", "", ""]), v(&["", "", "", ""]), v(&["2", "b", "", ""]), v(&[" ", ""])];
        let t = table_from_grid(g).unwrap();
        assert_eq!(t.header, v(&["id", "name"]));
        assert_eq!(t.rows, vec![v(&["1", "a"]), v(&["2", "b"])]);
    }

    #[test]
    fn grid_keeps_a_column_with_data_even_if_its_header_is_blank() {
        let t = table_from_grid(vec![v(&["id", ""]), v(&["1", "x"])]).unwrap();
        assert_eq!(t.header, v(&["id", "col2"]));
        assert_eq!(t.rows, vec![v(&["1", "x"])]);
    }

    #[test]
    fn grid_pads_short_rows_and_empty_sheet_is_an_error() {
        let t = table_from_grid(vec![v(&["a", "b", "c"]), v(&["1"]), v(&["2", "x", "y"])]).unwrap();
        assert_eq!(t.rows, vec![v(&["1", "", ""]), v(&["2", "x", "y"])]);
        assert!(table_from_grid(vec![]).is_err());
        assert!(table_from_grid(vec![v(&["", " "]), v(&[""])]).is_err());
    }

    #[test]
    fn grid_with_only_a_header_has_no_rows() {
        let t = table_from_grid(vec![v(&["a", "b"])]).unwrap();
        assert_eq!(t.header, v(&["a", "b"]));
        assert!(t.rows.is_empty());
    }
}
