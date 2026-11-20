//! 排序 / 过滤下推：把用户的 SELECT 包成子查询，再追加 WHERE / ORDER BY / LIMIT。
//!
//! 为什么单独测：网格的排序与过滤不在客户端做（百万行会卡），而是改写 SQL 交给数据库。
//! 改写错了，表现为排序列引用错、过滤把用户的语句截断、或对非 SELECT 语句也被包起来执行。

use crate::Dialect;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    pub base: String,
    /// 用户在过滤栏输入的 WHERE 条件（不含 WHERE 关键字）
    pub filter: Option<String>,
    /// (列名, 是否降序)
    pub order: Vec<(String, bool)>,
    pub limit: Option<u64>,
    pub offset: u64,
}

fn clean_base(base: &str) -> Result<String, String> {
    let b = base.trim().trim_end_matches(';').trim().to_string();
    if crate::split::split(&b).len() > 1 {
        return Err(crate::errcode::coded("只能对单条查询排序/过滤", "err.page_single", &[]));
    }
    match crate::classify::leading_keyword(&b).as_str() {
        "select" | "with" => Ok(b),
        _ => Err(crate::errcode::coded("只有 SELECT 查询可以排序/过滤", "err.page_select", &[])),
    }
}

/// 过滤条件里不允许出现行注释/块注释（会吞掉后面的 ORDER BY），也不允许多条语句。
fn check_filter(f: &str) -> Result<(), String> {
    if crate::split::split(f).len() > 1 {
        return Err(crate::errcode::coded("过滤条件里不能包含多条语句", "err.filter_multi", &[]));
    }
    let stripped = crate::classify::strip_literals(f);
    // strip_literals 已去掉注释内容，原文更长说明里面有注释
    if stripped.len() != f.len() && (f.contains("--") || f.contains("/*")) {
        let outside = stripped.replace(' ', "");
        let _ = outside;
        if has_comment_outside_quotes(f) {
            return Err(crate::errcode::coded("过滤条件里不能包含注释", "err.filter_comment", &[]));
        }
    }
    Ok(())
}

fn has_comment_outside_quotes(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
                i += 1;
            }
            b'-' if b.get(i + 1) == Some(&b'-') => return true,
            b'/' if b.get(i + 1) == Some(&b'*') => return true,
            _ => i += 1,
        }
    }
    false
}

pub fn build(d: Dialect, q: &Query) -> Result<String, String> {
    let base = clean_base(&q.base)?;
    let filter = q.filter.as_deref().map(str::trim).filter(|f| !f.is_empty());
    if let Some(f) = filter {
        check_filter(f)?;
    }
    if filter.is_none() && q.order.is_empty() && q.limit.is_none() && q.offset == 0 {
        return Ok(base);
    }
    let mut sql = format!("SELECT * FROM ({base}) AS _q");
    if let Some(f) = filter {
        sql.push_str(&format!(" WHERE {f}"));
    }
    if !q.order.is_empty() {
        let parts: Vec<String> = q.order.iter().map(|(c, desc)| format!("{} {}", d.quote_ident(c), if *desc { "DESC" } else { "ASC" })).collect();
        sql.push_str(&format!(" ORDER BY {}", parts.join(", ")));
    }
    match (q.limit, q.offset) {
        (Some(l), 0) => sql.push_str(&format!(" LIMIT {l}")),
        (Some(l), o) => sql.push_str(&format!(" LIMIT {l} OFFSET {o}")),
        (None, 0) => {}
        (None, o) => match d {
            Dialect::Postgres => sql.push_str(&format!(" OFFSET {o}")),
            Dialect::Mysql => sql.push_str(&format!(" LIMIT 18446744073709551615 OFFSET {o}")),
            Dialect::Sqlite => sql.push_str(&format!(" LIMIT -1 OFFSET {o}")),
        },
    }
    Ok(sql)
}

pub fn count_query(base: &str) -> Result<String, String> {
    Ok(format!("SELECT COUNT(*) FROM ({}) AS _q", clean_base(base)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(base: &str) -> Query {
        Query { base: base.into(), ..Default::default() }
    }

    #[test]
    fn no_changes_returns_base_without_semicolon() {
        assert_eq!(build(Dialect::Postgres, &q("select * from t;")).unwrap(), "select * from t");
    }

    #[test]
    fn wraps_with_filter_order_limit_offset() {
        let query = Query { base: "select * from t".into(), filter: Some("a > 1".into()), order: vec![("name".into(), true), ("id".into(), false)], limit: Some(100), offset: 200 };
        assert_eq!(build(Dialect::Postgres, &query).unwrap(), "SELECT * FROM (select * from t) AS _q WHERE a > 1 ORDER BY \"name\" DESC, \"id\" ASC LIMIT 100 OFFSET 200");
        assert_eq!(build(Dialect::Mysql, &query).unwrap(), "SELECT * FROM (select * from t) AS _q WHERE a > 1 ORDER BY `name` DESC, `id` ASC LIMIT 100 OFFSET 200");
    }

    #[test]
    fn order_column_quotes_are_escaped() {
        let query = Query { base: "select 1".into(), order: vec![("we\"ird".into(), false)], ..Default::default() };
        assert!(build(Dialect::Sqlite, &query).unwrap().contains("\"we\"\"ird\" ASC"));
    }

    #[test]
    fn only_select_like_statements_can_be_wrapped() {
        let query = Query { base: "delete from t".into(), filter: Some("1=1".into()), ..Default::default() };
        assert!(build(Dialect::Postgres, &query).is_err());
        assert!(build(Dialect::Postgres, &q("update t set a=1")).is_err());
    }

    #[test]
    fn with_queries_are_allowed() {
        let query = Query { base: "with a as (select 1) select * from a".into(), limit: Some(5), ..Default::default() };
        assert!(build(Dialect::Postgres, &query).unwrap().ends_with("LIMIT 5"));
    }

    #[test]
    fn filter_cannot_smuggle_a_second_statement() {
        let query = Query { base: "select 1".into(), filter: Some("1=1; drop table t".into()), ..Default::default() };
        assert!(build(Dialect::Postgres, &query).is_err());
        // 分号在字符串里是允许的
        let ok = Query { base: "select 1".into(), filter: Some("a = 'x;y'".into()), ..Default::default() };
        assert!(build(Dialect::Postgres, &ok).is_ok());
    }

    #[test]
    fn blank_filter_is_ignored() {
        let query = Query { base: "select 1".into(), filter: Some("   ".into()), ..Default::default() };
        assert_eq!(build(Dialect::Postgres, &query).unwrap(), "select 1");
    }

    #[test]
    fn count_query_wraps_base() {
        assert_eq!(count_query("select * from t;").unwrap(), "SELECT COUNT(*) FROM (select * from t) AS _q");
        assert!(count_query("drop table t").is_err());
    }
}
