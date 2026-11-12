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
        return Err("文件是空的".into());
    }
    let mut records: Vec<Vec<String>> = vec![];
    let mut field = String::new();
    let mut rec: Vec<String> = vec![];
    let mut in_q = false;
    let mut was_quoted = false;
    let mut chars = text.chars().peekable();
    let mut push_rec = |rec: &mut Vec<String>, field: &mut String, quoted: bool, records: &mut Vec<Vec<String>>| {
        rec.push(std::mem::take(field));
        // 跳过空行（只有一个空字段且没引号）
        if !(rec.len() == 1 && rec[0].is_empty() && !quoted) {
            records.push(std::mem::take(rec));
        } else {
            rec.clear();
        }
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
        return Err("引号没有闭合".into());
    }
    if !field.is_empty() || !rec.is_empty() {
        push_rec(&mut rec, &mut field, was_quoted, &mut records);
    }
    let mut it = records.into_iter();
    let header = it.next().ok_or("没有表头")?;
    let n = header.len();
    let rows = it
        .map(|mut r| {
            if r.len() < n {
                r.resize(n, String::new());
            }
            r
        })
        .collect();
    Ok(CsvTable { header, rows })
}

/// JSON 导入：顶层是对象数组（或 JSON Lines）。列 = 所有对象出现过的键（按首次出现顺序），
/// 缺失的键留空（导入时即 NULL）；嵌套对象/数组保留为 JSON 文本。
pub fn parse_json_rows(text: &str) -> Result<CsvTable, String> {
    use serde_json::Value as J;
    let t = text.trim_start_matches('\u{feff}').trim();
    if t.is_empty() {
        return Err("文件是空的".into());
    }
    let items: Vec<J> = match serde_json::from_str::<J>(t) {
        Ok(J::Array(a)) => a,
        Ok(J::Object(o)) => vec![J::Object(o)],
        Ok(_) => return Err("JSON 顶层必须是对象数组".into()),
        // 不是单个 JSON 文档：按 JSON Lines 逐行解析
        Err(_) => t.lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str::<J>(l).map_err(|e| format!("无法解析：{e}"))).collect::<Result<_, _>>()?,
    };
    let mut header: Vec<String> = vec![];
    for it in &items {
        let J::Object(o) = it else { return Err("数组里的每一项都必须是对象".into()) };
        for k in o.keys() {
            if !header.contains(k) {
                header.push(k.clone());
            }
        }
    }
    if header.is_empty() {
        return Err("没有找到任何字段".into());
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
    if v.is_empty() {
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
        (Inferred::Float, Dialect::Postgres) => "DOUBLE PRECISION",
        (Inferred::Float, Dialect::Mysql) => "DOUBLE",
        (Inferred::Float, Dialect::Sqlite) => "REAL",
        (Inferred::Bool, Dialect::Postgres) => "BOOLEAN",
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
}
