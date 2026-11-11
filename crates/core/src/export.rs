//! 结果导出：CSV / JSON / Markdown / INSERT 语句。
//!
//! 为什么单独测：导出的文件会被 Excel、别的数据库直接吃进去。引号/换行/NULL/分隔符转义错了，
//! 表现为列错位、数据被截断、导入报错甚至注入。

use crate::value::{Column, Value};
use sqlkit::Dialect;
use sqlkit::dml::{Lit, literal};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Csv,
    Tsv,
    Json,
    Markdown,
    Insert,
}

impl Format {
    pub fn ext(self) -> &'static str {
        match self {
            Format::Csv => "csv",
            Format::Tsv => "tsv",
            Format::Json => "json",
            Format::Markdown => "md",
            Format::Insert => "sql",
        }
    }
}

fn csv_field(s: &str, sep: char) -> String {
    if s.contains(sep) || s.contains('"') || s.contains('\n') || s.contains('\r') {
        format!("\"{}\"", s.replace('"', "\"\""))
    } else {
        s.to_string()
    }
}

fn json_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn json_value(v: &Value) -> String {
    match v {
        Value::Null => "null".into(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) if f.is_finite() => f.to_string(),
        Value::Float(_) => "null".into(),
        Value::Json(s) => s.to_string(), // 已是合法 JSON 文本
        other => json_str(&other.display()),
    }
}

fn to_lit(v: &Value) -> Lit {
    match v {
        Value::Null => Lit::Null,
        Value::Bool(b) => Lit::Bool(*b),
        Value::Int(i) => Lit::Int(*i),
        Value::Float(f) => Lit::Float(*f),
        other => Lit::Text(other.display()),
    }
}

/// 逐行流式导出：`rows` 是迭代器，避免为导出再复制一份 100 万行。
/// `table` 仅 Insert 格式使用。
pub fn export<'a>(fmt: Format, d: Dialect, table: &str, cols: &[Column], rows: impl Iterator<Item = &'a Vec<Value>>, out: &mut dyn FnMut(&str)) {
    match fmt {
        Format::Csv | Format::Tsv => {
            let sep = if fmt == Format::Csv { ',' } else { '\t' };
            out(&format!("{}\n", cols.iter().map(|c| csv_field(&c.name, sep)).collect::<Vec<_>>().join(&sep.to_string())));
            for r in rows {
                out(&format!("{}\n", r.iter().map(|v| csv_field(&v.to_plain(), sep)).collect::<Vec<_>>().join(&sep.to_string())));
            }
        }
        Format::Json => {
            out("[");
            for (i, r) in rows.enumerate() {
                let obj: Vec<String> = cols.iter().zip(r).map(|(c, v)| format!("{}:{}", json_str(&c.name), json_value(v))).collect();
                out(&format!("{}\n  {{{}}}", if i == 0 { "" } else { "," }, obj.join(",")));
            }
            out("\n]\n");
        }
        Format::Markdown => {
            let esc = |s: &str| s.replace('|', "\\|").replace('\n', " ");
            out(&format!("| {} |\n", cols.iter().map(|c| esc(&c.name)).collect::<Vec<_>>().join(" | ")));
            out(&format!("|{}|\n", cols.iter().map(|_| " --- ").collect::<Vec<_>>().join("|")));
            for r in rows {
                out(&format!("| {} |\n", r.iter().map(|v| if v.is_null() { "NULL".to_string() } else { esc(&v.display()) }).collect::<Vec<_>>().join(" | ")));
            }
        }
        Format::Insert => {
            let names = cols.iter().map(|c| d.quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
            for r in rows {
                let vals = r.iter().map(|v| literal(d, &to_lit(v))).collect::<Vec<_>>().join(", ");
                out(&format!("INSERT INTO {} ({names}) VALUES ({vals});\n", d.quote_ident(table)));
            }
        }
    }
}

/// 把若干行合成多行 INSERT（每条语句最多 `per_stmt` 行）。逐语句返回，值里的换行不会被破坏。
pub fn insert_statements(d: Dialect, table: &str, cols: &[Column], rows: &[Vec<Value>], per_stmt: usize) -> Vec<String> {
    let names = cols.iter().map(|c| d.quote_ident(&c.name)).collect::<Vec<_>>().join(", ");
    rows.chunks(per_stmt.max(1))
        .map(|chunk| {
            let vals = chunk.iter().map(|r| format!("({})", r.iter().map(|v| literal(d, &to_lit(v))).collect::<Vec<_>>().join(", "))).collect::<Vec<_>>().join(", ");
            format!("INSERT INTO {} ({names}) VALUES {vals};", d.quote_ident(table))
        })
        .collect()
}

pub fn export_string<'a>(fmt: Format, d: Dialect, table: &str, cols: &[Column], rows: impl Iterator<Item = &'a Vec<Value>>) -> String {
    let mut s = String::new();
    export(fmt, d, table, cols, rows, &mut |p| s.push_str(p));
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cols() -> Vec<Column> {
        ["id", "note"].iter().map(|n| Column { name: n.to_string(), type_name: String::new() }).collect()
    }
    fn rows() -> Vec<Vec<Value>> {
        vec![
            vec![Value::Int(1), Value::Text("plain".into())],
            vec![Value::Int(2), Value::Text("a,b \"q\"\nline".into())],
            vec![Value::Int(3), Value::Null],
        ]
    }
    fn go(f: Format) -> String {
        export_string(f, Dialect::Postgres, "t", &cols(), rows().iter())
    }

    #[test]
    fn csv_quotes_commas_quotes_newlines_and_nulls_are_empty() {
        assert_eq!(go(Format::Csv), "id,note\n1,plain\n2,\"a,b \"\"q\"\"\nline\"\n3,\n");
    }

    #[test]
    fn tsv_uses_tabs_and_quotes_only_when_needed() {
        let s = go(Format::Tsv);
        assert!(s.starts_with("id\tnote\n1\tplain\n"));
        assert!(s.contains("2\t\"a,b \"\"q\"\"\nline\""));
    }

    #[test]
    fn json_is_valid_and_typed() {
        let s = go(Format::Json);
        assert!(s.contains(r#"{"id":1,"note":"plain"}"#));
        assert!(s.contains(r#""note":"a,b \"q\"\nline""#));
        assert!(s.contains(r#"{"id":3,"note":null}"#));
        assert!(s.trim_start().starts_with('[') && s.trim_end().ends_with(']'));
    }

    #[test]
    fn json_column_embeds_raw_json_and_nan_becomes_null() {
        let c = vec![Column { name: "j".into(), type_name: String::new() }, Column { name: "f".into(), type_name: String::new() }];
        let r = vec![vec![Value::Json("{\"a\":1}".into()), Value::Float(f64::NAN)]];
        let s = export_string(Format::Json, Dialect::Sqlite, "t", &c, r.iter());
        assert!(s.contains(r#"{"j":{"a":1},"f":null}"#), "{s}");
    }

    #[test]
    fn markdown_escapes_pipes_and_shows_null() {
        let c = cols();
        let r = vec![vec![Value::Int(1), Value::Text("a|b".into())], vec![Value::Int(2), Value::Null]];
        let s = export_string(Format::Markdown, Dialect::Sqlite, "t", &c, r.iter());
        assert_eq!(s, "| id | note |\n| --- | --- |\n| 1 | a\\|b |\n| 2 | NULL |\n");
    }

    #[test]
    fn multi_row_inserts_are_chunked_and_keep_newlines_inside_values() {
        let rows: Vec<Vec<Value>> = (0..5).map(|i| vec![Value::Int(i), Value::Text(format!("a\nb{i}").into())]).collect();
        let out = insert_statements(Dialect::Postgres, "t", &cols(), &rows, 2);
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], "INSERT INTO \"t\" (\"id\", \"note\") VALUES (0, 'a\nb0'), (1, 'a\nb1');");
        assert!(out[2].ends_with("VALUES (4, 'a\nb4');"));
        assert!(insert_statements(Dialect::Postgres, "t", &cols(), &[], 10).is_empty());
    }

    #[test]
    fn insert_uses_dialect_quoting_and_escapes() {
        let s = go(Format::Insert);
        assert!(s.starts_with("INSERT INTO \"t\" (\"id\", \"note\") VALUES (1, 'plain');\n"));
        assert!(s.contains("VALUES (3, NULL);"));
        let m = export_string(Format::Insert, Dialect::Mysql, "t", &cols(), vec![vec![Value::Int(1), Value::Text("it's \\".into())]].iter());
        assert_eq!(m, "INSERT INTO `t` (`id`, `note`) VALUES (1, 'it''s \\\\');\n");
    }
}
