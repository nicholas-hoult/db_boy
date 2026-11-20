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
    Text(String),
}

pub fn literal(d: Dialect, v: &Lit) -> String {
    match v {
        Lit::Null => "NULL".into(),
        Lit::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Lit::Int(i) => i.to_string(),
        Lit::Float(f) if f.is_finite() => f.to_string(),
        Lit::Float(_) => "NULL".into(),
        Lit::Text(s) => {
            let mut o = String::with_capacity(s.len() + 2);
            o.push('\'');
            for ch in s.chars() {
                match ch {
                    '\'' => o.push_str("''"),
                    '\\' if d == Dialect::Mysql => o.push_str("\\\\"),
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
