//! SQL 参数：`:name` 占位符的提取与代入。
//!
//! 为什么单独测：执行前弹窗让用户填值，再把值写回语句。提取错了（把字符串里的 `':00'`、
//! PG 的 `::int` 类型转换当参数）会弹出多余的框或改坏语句；代入时转义错了就是 SQL 注入或字符串截断。

use crate::dml::{is_number_literal, literal, Lit};
use crate::Dialect;
use std::collections::HashMap;

/// 一处占位符在原文中的字节范围（含冒号）与参数名
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub name: String,
}

/// 扫描全部占位符（出现顺序，含重复）。不分方言（按 PG / SQLite 的规则）；知道连接引擎时用 [`scan_for`]。
pub fn scan(sql: &str) -> Vec<Span> {
    scan_for(Dialect::Postgres, sql)
}

/// 按方言扫描。MySQL 与其它方言的区别（和 `split::split_for` 一致）：`'…'` / `"…"` 里反斜杠是转义
/// （`'it\'s :a'` 是一个字符串），`#` 开头到行尾是注释；反引号里不转义。
pub fn scan_for(d: Dialect, sql: &str) -> Vec<Span> {
    let mysql = d.backslash_escapes() && d.hash_comment();
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let ident_start = |c: u8| c.is_ascii_alphabetic() || c == b'_';
    let ident_char = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    while i < b.len() {
        match b[i] {
            // 字符串 / 引用标识符：连续两个引号是转义；MySQL 的字符串里反斜杠也是转义
            q @ (b'\'' | b'"' | b'`') => {
                let backslash = mysql && q != b'`';
                i += 1;
                while i < b.len() {
                    if backslash && b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        if i + 1 < b.len() && b[i + 1] == q {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'#' if mysql => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            // 标识符中间的 `$`（`a$b$`）不是美元引用的开头
            b'$' if i > 0 && ident_char(b[i - 1]) => i += 1,
            // 美元引用：$tag$ … $tag$（tag 可为空）
            b'$' => {
                let mut j = i + 1;
                while j < b.len() && ident_char(b[j]) {
                    j += 1;
                }
                if b.get(j) == Some(&b'$') && !b[i + 1..j].first().is_some_and(|c| c.is_ascii_digit()) {
                    let tag = &sql[i..=j];
                    match sql[j + 1..].find(tag) {
                        Some(off) => i = j + 1 + off + tag.len(),
                        None => i = b.len(),
                    }
                } else {
                    i += 1;
                }
            }
            b':' => {
                // `::` 类型转换：整体跳过（后面紧跟的 `:a` 是下一个冒号，不受影响）
                if b.get(i + 1) == Some(&b':') {
                    i += 2;
                    continue;
                }
                let prev_ok = i == 0 || !(ident_char(b[i - 1]) || b[i - 1] == b':');
                if prev_ok && b.get(i + 1).is_some_and(|&c| ident_start(c)) {
                    let mut j = i + 1;
                    while j < b.len() && ident_char(b[j]) {
                        j += 1;
                    }
                    out.push(Span { start: i, end: j, name: sql[i + 1..j].to_string() });
                    i = j;
                } else {
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    out
}

/// 去重后的参数名，按首次出现顺序。不分方言；知道连接引擎时用 [`names_for`]。
pub fn names(sql: &str) -> Vec<String> {
    names_for(Dialect::Postgres, sql)
}

/// 按方言的 [`names`]（规则见 [`scan_for`]）
pub fn names_for(d: Dialect, sql: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for s in scan_for(d, sql) {
        if !out.contains(&s.name) {
            out.push(s.name);
        }
    }
    out
}

/// 把用户输入的文本解析成字面量类型：`null`→NULL、`true/false`→布尔、规范整数→Int、规范小数 / 科学计数法→原文数字（Num）、
/// `'…'` 强制文本（`''` 还原为单引号）、其余（含 `007` 这类前导零）→文本。
pub fn parse_value(raw: &str) -> Lit {
    let t = raw.trim();
    if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        return Lit::Text(t[1..t.len() - 1].replace("''", "'"));
    }
    if t.eq_ignore_ascii_case("null") {
        return Lit::Null;
    }
    if t.eq_ignore_ascii_case("true") {
        return Lit::Bool(true);
    }
    if t.eq_ignore_ascii_case("false") {
        return Lit::Bool(false);
    }
    // 规范整数：不含前导零（`007` 这类编码按文本）；超出 i64 的按文本，避免静默丢精度
    let digits = t.strip_prefix('-').unwrap_or(t);
    if !digits.is_empty() && digits.bytes().all(|c| c.is_ascii_digit()) && (digits == "0" || !digits.starts_with('0')) {
        if let Ok(i) = t.parse::<i64>() {
            return Lit::Int(i);
        }
        return Lit::Text(raw.trim().to_string());
    }
    // 规范小数 `12.34` / 科学计数法 `1.5e-3`：保留原文代入。经 f64 往返会丢精度
    // （`12345678901234567.5` 变成 `12345678901234568`，WHERE 匹配到别的行）
    if is_number_literal(t) {
        return Lit::Num(t.to_string());
    }
    Lit::Text(raw.trim().to_string())
}

/// 用 `values` 里的字面量替换占位符；没有给值的参数原样保留。
pub fn substitute(sql: &str, d: Dialect, values: &HashMap<String, Lit>) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut last = 0usize;
    for sp in scan_for(d, sql) {
        if let Some(v) = values.get(&sp.name) {
            out.push_str(&sql[last..sp.start]);
            out.push_str(&literal(d, v));
            last = sp.end;
        }
    }
    out.push_str(&sql[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn n(sql: &str) -> Vec<String> {
        names(sql)
    }

    #[test]
    fn finds_names_in_order_without_duplicates() {
        assert_eq!(n("select * from t where a = :a and b = :b or c = :a"), vec!["a", "b"]);
        assert_eq!(scan("x = :a and y = :a").len(), 2);
    }

    #[test]
    fn spans_cover_the_colon_and_name() {
        let sql = "id = :user_id;";
        let s = &scan(sql)[0];
        assert_eq!(&sql[s.start..s.end], ":user_id");
        assert_eq!(s.name, "user_id");
    }

    #[test]
    fn ignores_strings_identifiers_and_comments() {
        assert!(n("select ':a', \":b\", `:c` from t").is_empty());
        assert!(n("select 1 -- where x = :a\n").is_empty());
        assert!(n("select /* :a */ 1").is_empty());
        assert!(n("select 'it''s :a' from t").is_empty());
    }

    /// 为什么测：MySQL 里 `'it\'s :a'` 是一个字符串。原来按 PG 规则在 `\'` 处认为字符串结束，
    /// 后面的 `:a` 被当成参数：用户执行时多弹一个参数框，填值后字符串内容被改掉；`#` 注释里的 `:a` 同理
    #[test]
    fn mysql_backslash_escapes_and_hash_comments_hide_params() {
        let my = |sql: &str| names_for(Dialect::Mysql, sql);
        assert!(my(r"select 'it\'s :a' from t").is_empty());
        assert!(my(r#"select "x\" :a" from t"#).is_empty());
        assert!(my("select 1 # where x = :a\n").is_empty());
        // `'a\\'` 是一个反斜杠，字符串到此结束，后面的 :b 是参数
        assert_eq!(my(r"select 'a\\', :b"), vec!["b"]);
        // 反引号里反斜杠不转义
        assert_eq!(my(r"select `a\`, :c from t"), vec!["c"]);
        // 其它方言反斜杠不是转义（PG 的 standard_conforming_strings），`#` 也不是注释
        assert_eq!(names_for(Dialect::Postgres, r"select 'it\'s :a' from t"), vec!["a"]);
        assert_eq!(names("select 1 # :a"), vec!["a"]);
    }

    #[test]
    fn mysql_substitution_leaves_escaped_strings_untouched() {
        let v = vals(&[("a", "1"), ("b", "2")]);
        assert_eq!(substitute(r"select 'it\'s :a', :b", Dialect::Mysql, &v), r"select 'it\'s :a', 2");
    }

    #[test]
    fn ignores_dollar_quoted_bodies() {
        assert!(n("create function f() returns int as $$ select :a $$ language sql").is_empty());
        assert!(n("do $body$ begin perform :a; end $body$").is_empty());
    }

    #[test]
    fn dollar_inside_an_identifier_does_not_hide_later_params() {
        // PG / MySQL 标识符里可以带 `$`：`a$b$` 不是美元引用的开头。原来后面整段被当成引用体，
        // `:id` 没被识别，执行时数据库收到字面的 `:id` 报语法错
        assert_eq!(n("select a$b$ from t where x = :id"), vec!["id"]);
        assert_eq!(n("select x$1 from t where y = :a"), vec!["a"]);
    }

    #[test]
    fn ignores_postgres_casts_and_assignment() {
        assert!(n("select a::int, b::text from t").is_empty());
        assert!(n("select x := 1").is_empty());
        // 转换后面紧跟真参数
        assert_eq!(n("select :a::int"), vec!["a"]);
    }

    #[test]
    fn ignores_time_like_and_slice_digits() {
        assert!(n("select '12:30:00', a[1:2] from t").is_empty());
    }

    #[test]
    fn name_must_start_with_letter_or_underscore() {
        assert!(n("select :1 from t").is_empty());
        assert_eq!(n("select :_x1"), vec!["_x1"]);
    }

    #[test]
    fn colon_right_after_identifier_char_is_not_a_param() {
        // 例如 JSON 路径 / 某些方言的 a:b 写法，不当成参数
        assert!(n("select a:b from t").is_empty());
    }

    #[test]
    fn parse_value_types() {
        assert_eq!(parse_value("null"), Lit::Null);
        assert_eq!(parse_value(" NULL "), Lit::Null);
        assert_eq!(parse_value("true"), Lit::Bool(true));
        assert_eq!(parse_value("FALSE"), Lit::Bool(false));
        assert_eq!(parse_value("42"), Lit::Int(42));
        assert_eq!(parse_value("-7"), Lit::Int(-7));
        assert_eq!(parse_value("1.5"), Lit::Num("1.5".into()));
        assert_eq!(parse_value("1e5"), Lit::Num("1e5".into()));
        assert_eq!(parse_value("abc"), Lit::Text("abc".into()));
        assert_eq!(parse_value(""), Lit::Text(String::new()));
    }

    #[test]
    fn parse_value_keeps_leading_zero_codes_and_special_floats_as_text() {
        assert_eq!(parse_value("007"), Lit::Text("007".into()));
        assert_eq!(parse_value("inf"), Lit::Text("inf".into()));
        assert_eq!(parse_value("nan"), Lit::Text("nan".into()));
        assert_eq!(parse_value("99999999999999999999"), Lit::Text("99999999999999999999".into()));
    }

    /// 为什么测：参数弹窗里填 `12345678901234567.5`，原来经 f64 代入成 `12345678901234568`，
    /// 用户看到 WHERE 查出别的行（或查不到）；`3.14159265358979323846` 被截成 `3.141592653589793`；
    /// `1.25e-3` 被当成文本 `'1.25e-3'`。现在小数和科学计数法按原文代入
    #[test]
    fn long_decimals_and_exponents_are_substituted_verbatim() {
        let v = vals(&[("a", "12345678901234567.5"), ("b", "0.1"), ("c", "-1.25e-3"), ("d", "3.14159265358979323846"), ("e", " 1E+05 ")]);
        assert_eq!(
            substitute("where a = :a and b = :b and c = :c and d = :d and e = :e", Dialect::Postgres, &v),
            "where a = 12345678901234567.5 and b = 0.1 and c = -1.25e-3 and d = 3.14159265358979323846 and e = 1E+05"
        );
    }

    /// 为什么测：原文直接进 SQL，只认规范数字；像数字又不是的（`.5`、`1.`、`01.5`、带尾巴的）一律当文本加引号
    #[test]
    fn number_like_but_invalid_input_stays_text() {
        for raw in [".5", "1.", "01.5", "1e", "1.5; drop table t", "1.5e5x", "+1.5"] {
            assert_eq!(parse_value(raw), Lit::Text(raw.to_string()), "{raw}");
        }
        assert_eq!(substitute("where n = :s", Dialect::Mysql, &vals(&[("s", "1.5 or 1=1")])), "where n = '1.5 or 1=1'");
    }

    #[test]
    fn quotes_force_text() {
        assert_eq!(parse_value("'42'"), Lit::Text("42".into()));
        assert_eq!(parse_value("'null'"), Lit::Text("null".into()));
        assert_eq!(parse_value("'it''s'"), Lit::Text("it's".into()));
        assert_eq!(parse_value("'"), Lit::Text("'".into()));
    }

    fn vals(pairs: &[(&str, &str)]) -> HashMap<String, Lit> {
        pairs.iter().map(|(k, v)| (k.to_string(), parse_value(v))).collect()
    }

    #[test]
    fn substitutes_every_occurrence_with_typed_literals() {
        let out = substitute("select * from t where a = :a and b = :b or c = :a", Dialect::Postgres, &vals(&[("a", "1"), ("b", "x")]));
        assert_eq!(out, "select * from t where a = 1 and b = 'x' or c = 1");
    }

    #[test]
    fn escapes_quotes_and_dialect_backslashes() {
        let v = vals(&[("s", "o'brien\\x")]);
        assert_eq!(substitute("where n = :s", Dialect::Postgres, &v), "where n = 'o''brien\\x'");
        assert_eq!(substitute("where n = :s", Dialect::Mysql, &v), "where n = 'o''brien\\\\x'");
    }

    #[test]
    fn injection_attempt_stays_inside_the_literal() {
        let v = vals(&[("s", "x'; drop table t; --")]);
        assert_eq!(substitute("where n = :s", Dialect::Sqlite, &v), "where n = 'x''; drop table t; --'");
    }

    #[test]
    fn missing_values_and_non_params_are_left_alone() {
        let out = substitute("select ':a', a::int, :a, :b", Dialect::Sqlite, &vals(&[("a", "5")]));
        assert_eq!(out, "select ':a', a::int, 5, :b");
    }

    #[test]
    fn substitution_keeps_cast_after_param() {
        assert_eq!(substitute("select :a::int", Dialect::Postgres, &vals(&[("a", "5")])), "select 5::int");
    }

    #[test]
    fn multibyte_text_around_params_is_preserved() {
        assert_eq!(substitute("-- 注释\nselect '中文', :名", Dialect::Sqlite, &vals(&[])), "-- 注释\nselect '中文', :名");
        // 非 ASCII 名字不当参数（只认 ASCII 标识符）
        assert!(names("select :名").is_empty());
    }
}
