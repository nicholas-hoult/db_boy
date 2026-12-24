//! 单元格编辑生成的 DML 预览。
//!
//! 为什么单独测：网格编辑先给用户看 UPDATE 语句再执行；字面量转义错了会改错行或注入，
//! 主键为空/复合主键处理错了会 UPDATE 整表。

use crate::Dialect;

#[derive(Debug, Clone, PartialEq)]
pub enum Lit {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// 数字的原文（SQL 参数里用户填的 `12345678901234567.5`、`1.25e-3`）：原样写进语句，不经 f64 往返丢精度。
    /// 写出前会再校验一次是合法数字字面量，不是就按文本加引号，构造方写错也注入不了。
    Num(String),
    Text(String),
}

/// 是否是规范的数字字面量：可选负号、整数部分（`0` 或不以 0 开头）、可选 `.数字`、可选 `e[+-]数字`。
/// 各方言都认这种写法；不认 `.5`、`1.`、`+1`、`007`、`inf` 等。
pub fn is_number_literal(s: &str) -> bool {
    let b = s.strip_prefix('-').unwrap_or(s).as_bytes();
    let digits_end = |from: usize| {
        let mut j = from;
        while j < b.len() && b[j].is_ascii_digit() {
            j += 1;
        }
        j
    };
    let int_end = digits_end(0);
    if int_end == 0 || (b[0] == b'0' && int_end > 1) {
        return false;
    }
    let mut j = int_end;
    if b.get(j) == Some(&b'.') {
        let k = digits_end(j + 1);
        if k == j + 1 {
            return false;
        }
        j = k;
    }
    if matches!(b.get(j), Some(b'e' | b'E')) {
        let mut k = j + 1;
        if matches!(b.get(k), Some(b'+' | b'-')) {
            k += 1;
        }
        let e = digits_end(k);
        if e == k {
            return false;
        }
        j = e;
    }
    j == b.len()
}

pub fn literal(d: Dialect, v: &Lit) -> String {
    match v {
        Lit::Null => "NULL".into(),
        Lit::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Lit::Int(i) => i.to_string(),
        Lit::Float(f) if f.is_finite() => f.to_string(),
        Lit::Float(_) => "NULL".into(),
        Lit::Num(n) if is_number_literal(n) => n.clone(),
        Lit::Num(n) => literal(d, &Lit::Text(n.clone())),
        Lit::Text(s) => {
            let mut o = String::with_capacity(s.len() + 2);
            o.push('\'');
            for ch in s.chars() {
                match ch {
                    '\'' => o.push_str("''"),
                    '\\' if d.backslash_escapes() => o.push_str("\\\\"),
                    c => o.push(c),
                }
            }
            o.push('\'');
            o
        }
    }
}

/// `UPDATE "t" SET "a" = 1 WHERE "id" = 2`；`key` 为空时返回 Err（禁止无主键更新）。
/// `"schema"."table"`（schema 为空则只有表名）
pub fn qualified(d: Dialect, schema: Option<&str>, name: &str) -> String {
    match schema.filter(|s| !s.is_empty()) {
        Some(s) => format!("{}.{}", d.quote_ident(s), d.quote_ident(name)),
        None => d.quote_ident(name),
    }
}

pub fn build_update(d: Dialect, table: &str, set: &[(&str, Lit)], key: &[(&str, Lit)]) -> Result<String, String> {
    build_update_in(d, &d.quote_ident(table), set, key)
}

/// `table_sql` 是已经引用好的表名（可含 schema）。
pub fn build_update_in(d: Dialect, table_sql: &str, set: &[(&str, Lit)], key: &[(&str, Lit)]) -> Result<String, String> {
    if key.is_empty() {
        return Err(crate::errcode::coded("缺少主键/唯一键，拒绝生成会影响多行的 UPDATE", "err.dml_no_key", &[]));
    }
    if set.is_empty() {
        return Err(crate::errcode::coded("没有要更新的列", "err.dml_no_set", &[]));
    }
    let sets: Vec<String> = set.iter().map(|(c, v)| format!("{} = {}", d.quote_ident(c), literal(d, v))).collect();
    let conds: Vec<String> = key
        .iter()
        .map(|(c, v)| match v {
            Lit::Null => format!("{} IS NULL", d.quote_ident(c)),
            v => format!("{} = {}", d.quote_ident(c), literal(d, v)),
        })
        .collect();
    Ok(format!("UPDATE {table_sql} SET {} WHERE {}", sets.join(", "), conds.join(" AND ")))
}

#[cfg(test)]
mod tests {
    #[test]
    fn clickhouse_text_literal_escapes_backslash_so_it_cannot_close_the_string() {
        // 文本以反斜杠结尾：不转义的话是 'abc\'，字符串没闭合
        assert_eq!(literal(Dialect::ClickHouse, &Lit::Text("abc\\".into())), "'abc\\\\'");
        assert_eq!(literal(Dialect::ClickHouse, &Lit::Text("it's".into())), "'it''s'");
        // 注入形态：反斜杠 + 引号
        assert_eq!(literal(Dialect::ClickHouse, &Lit::Text("\\' OR 1=1 --".into())), "'\\\\'' OR 1=1 --'");
        // PG 不变：反斜杠是普通字符
        assert_eq!(literal(Dialect::Postgres, &Lit::Text("abc\\".into())), "'abc\\'");
    }

    use super::*;
    use Dialect::*;

    #[test]
    fn literals() {
        assert_eq!(literal(Postgres, &Lit::Null), "NULL");
        assert_eq!(literal(Postgres, &Lit::Bool(true)), "TRUE");
        assert_eq!(literal(Postgres, &Lit::Int(-3)), "-3");
        assert_eq!(literal(Postgres, &Lit::Float(1.5)), "1.5");
        assert_eq!(literal(Postgres, &Lit::Text("it's".into())), "'it''s'");
    }

    #[test]
    fn mysql_escapes_backslash() {
        assert_eq!(literal(Mysql, &Lit::Text(r"a\b".into())), r"'a\\b'");
        assert_eq!(literal(Postgres, &Lit::Text(r"a\b".into())), r"'a\b'");
    }

    /// 为什么测：数字原文直接拼进 SQL，校验漏了就是注入口子；不合法的必须退回成带引号的文本
    #[test]
    fn number_text_is_written_verbatim_only_when_it_is_a_number() {
        assert_eq!(literal(Postgres, &Lit::Num("12345678901234567.5".into())), "12345678901234567.5");
        assert_eq!(literal(Mysql, &Lit::Num("-1.25E+3".into())), "-1.25E+3");
        assert_eq!(literal(Postgres, &Lit::Num("1 or 1=1".into())), "'1 or 1=1'");
        assert_eq!(literal(Sqlite, &Lit::Num("1'; drop table t; --".into())), "'1''; drop table t; --'");
    }

    #[test]
    fn number_literal_grammar() {
        for ok in ["0", "42", "-7", "0.1", "-0.5", "1e5", "1E+05", "2.5e-3", "12345678901234567.5"] {
            assert!(is_number_literal(ok), "{ok}");
        }
        for bad in ["", "-", ".5", "1.", "+1", "007", "01.5", "1e", "1e+", "1..5", "1.5.2", "inf", "nan", "1 ", "1e5x", "0x10"] {
            assert!(!is_number_literal(bad), "{bad}");
        }
    }

    #[test]
    fn non_finite_floats_become_null() {
        assert_eq!(literal(Sqlite, &Lit::Float(f64::NAN)), "NULL");
    }

    #[test]
    fn update_basic_and_composite_key() {
        let sql = build_update(Postgres, "users", &[("name", Lit::Text("A".into())), ("age", Lit::Int(3))], &[("id", Lit::Int(7))]).unwrap();
        assert_eq!(sql, r#"UPDATE "users" SET "name" = 'A', "age" = 3 WHERE "id" = 7"#);
        let sql = build_update(Mysql, "t", &[("a", Lit::Null)], &[("k1", Lit::Int(1)), ("k2", Lit::Text("x".into()))]).unwrap();
        assert_eq!(sql, "UPDATE `t` SET `a` = NULL WHERE `k1` = 1 AND `k2` = 'x'");
    }

    #[test]
    fn null_key_uses_is_null() {
        let sql = build_update(Sqlite, "t", &[("a", Lit::Int(1))], &[("k", Lit::Null)]).unwrap();
        assert!(sql.ends_with(r#"WHERE "k" IS NULL"#), "{sql}");
    }

    #[test]
    fn empty_key_or_set_rejected() {
        assert!(build_update(Postgres, "t", &[("a", Lit::Int(1))], &[]).is_err());
        assert!(build_update(Postgres, "t", &[], &[("id", Lit::Int(1))]).is_err());
    }

    #[test]
    fn qualified_names_quote_each_part() {
        assert_eq!(qualified(Postgres, Some("public"), "users"), "\"public\".\"users\"");
        assert_eq!(qualified(Mysql, Some("shop"), "o`rders"), "`shop`.`o``rders`");
        assert_eq!(qualified(Sqlite, None, "t"), "\"t\"");
        assert_eq!(qualified(Sqlite, Some(""), "t"), "\"t\"");
    }

    #[test]
    fn update_in_uses_the_prequoted_table() {
        let sql = build_update_in(Postgres, &qualified(Postgres, Some("s"), "t"), &[("a", Lit::Int(1))], &[("id", Lit::Int(2))]).unwrap();
        assert_eq!(sql, "UPDATE \"s\".\"t\" SET \"a\" = 1 WHERE \"id\" = 2");
    }

    #[test]
    fn identifier_quotes_are_escaped() {
        assert_eq!(Postgres.quote_ident(r#"we"ird"#), r#""we""ird""#);
        assert_eq!(Mysql.quote_ident("a`b"), "`a``b`");
    }
}
