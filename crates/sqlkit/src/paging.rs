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

fn clean_base(d: Dialect, base: &str) -> Result<String, String> {
    // 用拆分结果而不是 trim_end_matches(';')：`select 1; -- 备注` 这类「分号后面还有注释」也只算一条，
    // 而且拆出来的语句不带结尾分号（带着分号包进子查询会直接报语法错）
    let mut stmts = crate::split::split_for(d, base);
    if stmts.len() > 1 {
        return Err(crate::errcode::coded("只能对单条查询排序/过滤", "err.page_single", &[]));
    }
    let b = stmts.pop().map(|s| s.text).unwrap_or_default();
    match crate::classify::leading_keyword(&b).as_str() {
        "select" | "with" => Ok(b),
        _ => Err(crate::errcode::coded("只有 SELECT 查询可以排序/过滤", "err.page_select", &[])),
    }
}

/// 从引号 `b[i]` 开始跳过整段字符串 / 引号标识符，返回收尾引号之后的位置。
/// MySQL 的 `'…'` / `"…"` 里反斜杠是转义（`'a\'b'` 是一个字符串），其它方言没有。
fn skip_quoted(b: &[u8], mut i: usize, mysql: bool) -> usize {
    let q = b[i];
    let backslash = mysql && q != b'`';
    i += 1;
    while i < b.len() && b[i] != q {
        i += if backslash && b[i] == b'\\' { 2 } else { 1 };
    }
    i + 1
}

/// 是否是行注释的开头：`--`，MySQL 另有 `#`
fn line_comment_at(b: &[u8], i: usize, mysql: bool) -> bool {
    (b[i] == b'-' && b.get(i + 1) == Some(&b'-')) || (mysql && b[i] == b'#')
}

/// 语句是否以未结束的行注释收尾（`select * from t -- 最近的`）。
/// 包进子查询时右括号会被这条注释吞掉，数据库报语法错——点列头排序、翻页数总数都会中招。
fn ends_in_line_comment(s: &str, mysql: bool) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => i = skip_quoted(b, i, mysql),
            _ if line_comment_at(b, i, mysql) => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                if i >= b.len() {
                    return true;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }
    false
}

/// 把基础查询包成 `(…)`；结尾是行注释时先换行，免得右括号被吞
fn subquery(base: &str, mysql: bool) -> String {
    if ends_in_line_comment(base, mysql) {
        format!("({base}\n)")
    } else {
        format!("({base})")
    }
}

/// 过滤条件里不允许出现行注释/块注释（会吞掉后面的 ORDER BY），也不允许多条语句。
fn check_filter(d: Dialect, f: &str) -> Result<(), String> {
    if crate::split::split_for(d, f).len() > 1 {
        return Err(crate::errcode::coded("过滤条件里不能包含多条语句", "err.filter_multi", &[]));
    }
    // 直接判断，不再靠「去掉字面量后的长度和原文是否相等」来猜：非 ASCII 字符会让两边长度恰好对上，注释就漏过去了
    if has_comment_outside_quotes(f, d.backslash_escapes()) {
        return Err(crate::errcode::coded("过滤条件里不能包含注释", "err.filter_comment", &[]));
    }
    Ok(())
}

fn has_comment_outside_quotes(s: &str, mysql: bool) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => i = skip_quoted(b, i, mysql),
            _ if line_comment_at(b, i, mysql) => return true,
            b'/' if b.get(i + 1) == Some(&b'*') => return true,
            _ => i += 1,
        }
    }
    false
}

pub fn build(d: Dialect, q: &Query) -> Result<String, String> {
    let base = clean_base(d, &q.base)?;
    let filter = q.filter.as_deref().map(str::trim).filter(|f| !f.is_empty());
    if let Some(f) = filter {
        check_filter(d, f)?;
    }
    if !needs_wrap(q) {
        return Ok(base);
    }
    let mut sql = format!("SELECT * FROM {} AS _q", subquery(&base, d.backslash_escapes()));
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
            Dialect::Postgres | Dialect::ClickHouse => sql.push_str(&format!(" OFFSET {o}")),
            Dialect::Mysql => sql.push_str(&format!(" LIMIT 18446744073709551615 OFFSET {o}")),
            Dialect::Sqlite => sql.push_str(&format!(" LIMIT -1 OFFSET {o}")),
        },
    }
    Ok(sql)
}

/// 是否要把基础查询包成子查询（有过滤 / 排序 / 分页）
fn needs_wrap(q: &Query) -> bool {
    q.filter.as_deref().is_some_and(|f| !f.trim().is_empty()) || !q.order.is_empty() || q.limit.is_some() || q.offset != 0
}

/// 包子查询前按当前结果的列名检查重名列。`select * from a join b`（两边都有 `id`）包进子查询后：
/// MySQL 直接报 `Duplicate column name`（不管排序哪一列）；PG / SQLite 只在按重名列排序时报列名有歧义。
/// 提前拦下，提示给重名列起别名，而不是把数据库那句看不出原因的报错丢给用户。
pub fn check_columns(d: Dialect, columns: &[&str], q: &Query) -> Result<(), String> {
    if !needs_wrap(q) {
        return Ok(());
    }
    // MySQL 列名不区分大小写，`ID` 和 `id` 也算重名
    let key = |c: &str| if d == Dialect::Mysql { c.to_ascii_lowercase() } else { c.to_string() };
    let dup = |name: &str| columns.iter().filter(|c| key(c) == key(name)).count() > 1;
    if d == Dialect::Mysql {
        if let Some(c) = columns.iter().find(|c| dup(c)) {
            return Err(crate::errcode::coded(format!("结果里有重名的列 {c}，MySQL 不能对这种结果排序 / 过滤：请在查询里给重名列起别名（如 b.{c} AS b_{c}）"), "err.page_dup_mysql", &[*c]));
        }
    } else if let Some((c, _)) = q.order.iter().find(|(c, _)| dup(c)) {
        return Err(crate::errcode::coded(format!("结果里有不止一个名为 {c} 的列，不知道按哪一列排序：请在查询里给重名列起别名"), "err.page_dup_order", &[c.as_str()]));
    }
    Ok(())
}

pub fn count_query(base: &str) -> Result<String, String> {
    Ok(format!("SELECT COUNT(*) FROM {} AS _q", subquery(&clean_base(Dialect::Postgres, base)?, false)))
}

/// 侧栏点开表时默认读取的行数。
/// 为什么单独定：慢链路或宽行的表上读行耗时与行数成正比，1000 行可能要几分钟；100 与分页每页行数一致，够看数据又不拖。
pub const TABLE_PREVIEW_LIMIT: usize = 100;

/// 点开表时生成的查询；`quoted_name` 是已经按方言加好引号的表名。
pub fn table_preview_sql(quoted_name: &str) -> String {
    format!("SELECT * FROM {quoted_name} LIMIT {TABLE_PREVIEW_LIMIT}")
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
    fn filter_comment_is_refused_even_with_non_ascii_text() {
        // 原来靠「去掉字面量后长度是否和原文相等」判断有没有注释：`名=1--x` 里中文逐字节展开 +3、注释 -3，
        // 长度恰好相等，注释漏过检查，会把后面的 ORDER BY / 右括号吞掉
        for f in ["名=1--x", "a = 1 -- 备注", "名 = 1 /* x */", "a = '中' -- c"] {
            let q = Query { base: "select 1".into(), filter: Some(f.into()), ..Default::default() };
            assert!(build(Dialect::Postgres, &q).is_err(), "{f}");
        }
        let ok = Query { base: "select 1".into(), filter: Some("名 = '-- 不是注释' and 年 > 1".into()), ..Default::default() };
        assert!(build(Dialect::Postgres, &ok).is_ok());
    }

    #[test]
    fn blank_filter_is_ignored() {
        let query = Query { base: "select 1".into(), filter: Some("   ".into()), ..Default::default() };
        assert_eq!(build(Dialect::Postgres, &query).unwrap(), "select 1");
    }

    #[test]
    fn trailing_line_comment_does_not_swallow_the_closing_paren() {
        // 用户在查询末尾写了注释，再点列头排序：右括号不能落在注释里
        let query = Query { base: "select * from t -- 最近的".into(), order: vec![("id".into(), true)], ..Default::default() };
        assert_eq!(build(Dialect::Postgres, &query).unwrap(), "SELECT * FROM (select * from t -- 最近的\n) AS _q ORDER BY \"id\" DESC");
        assert_eq!(count_query("select 1 -- c").unwrap(), "SELECT COUNT(*) FROM (select 1 -- c\n) AS _q");
    }

    #[test]
    fn comment_markers_inside_strings_or_closed_comments_add_no_newline() {
        assert_eq!(count_query("select '--' from t").unwrap(), "SELECT COUNT(*) FROM (select '--' from t) AS _q");
        assert_eq!(count_query("select 1 /* x -- y */").unwrap(), "SELECT COUNT(*) FROM (select 1 /* x -- y */) AS _q");
        assert_eq!(count_query("select 1 -- c\nfrom t").unwrap(), "SELECT COUNT(*) FROM (select 1 -- c\nfrom t) AS _q");
    }

    #[test]
    fn semicolon_followed_by_a_comment_is_still_one_statement() {
        let query = Query { base: "select * from t; -- done".into(), limit: Some(10), ..Default::default() };
        assert_eq!(build(Dialect::Postgres, &query).unwrap(), "SELECT * FROM (select * from t) AS _q LIMIT 10");
        assert_eq!(count_query("select 1;;").unwrap(), "SELECT COUNT(*) FROM (select 1) AS _q");
        assert!(count_query("select 1; select 2").is_err());
    }

    #[test]
    fn count_query_wraps_base() {
        assert_eq!(count_query("select * from t;").unwrap(), "SELECT COUNT(*) FROM (select * from t) AS _q");
        assert!(count_query("drop table t").is_err());
    }

    #[test]
    fn mysql_backslash_escaped_quote_in_base_does_not_break_wrapping() {
        // `'it\'s;x'` 在 MySQL 里是一个字符串：不能当成两条语句拒绝
        let mut q = q(r"select * from t where a = 'it\'s;x'");
        q.order = vec![("a".into(), false)];
        assert_eq!(build(Dialect::Mysql, &q).unwrap(), r"SELECT * FROM (select * from t where a = 'it\'s;x') AS _q ORDER BY `a` ASC");
        // 字符串里的 `--` 不会被当成结尾注释而多加换行
        let mut q2 = self::q(r"select 'a\' -- b'");
        q2.limit = Some(10);
        assert_eq!(build(Dialect::Mysql, &q2).unwrap(), r"SELECT * FROM (select 'a\' -- b') AS _q LIMIT 10");
    }

    #[test]
    fn mysql_hash_comment_at_the_end_of_base_gets_a_newline() {
        let mut q = q("select * from t # 最近的");
        q.limit = Some(10);
        assert_eq!(build(Dialect::Mysql, &q).unwrap(), "SELECT * FROM (select * from t # 最近的\n) AS _q LIMIT 10");
        // PG 的 `#` 是异或，不是注释
        let mut p = self::q("select 1 # 2");
        p.limit = Some(10);
        assert_eq!(build(Dialect::Postgres, &p).unwrap(), "SELECT * FROM (select 1 # 2) AS _q LIMIT 10");
    }

    #[test]
    fn mysql_filter_cannot_comment_out_order_and_limit_with_hash() {
        // `a = 1 #` 会把后面拼上的 ORDER BY / LIMIT 注释掉，大表上变成不带 LIMIT 的全表读取
        let mut q = q("select * from t");
        q.filter = Some("a = 1 #".into());
        q.limit = Some(100);
        assert!(build(Dialect::Mysql, &q).is_err());
        // 字符串里的 `#` 可以
        q.filter = Some("a = '#1'".into());
        assert!(build(Dialect::Mysql, &q).is_ok());
        // 反斜杠转义的引号后面的 `--` 仍在字符串里
        q.filter = Some(r"a = 'x\' -- y'".into());
        assert!(build(Dialect::Mysql, &q).is_ok());
    }

    #[test]
    fn duplicate_columns_are_refused_before_reaching_mysql() {
        let mut q = q("select * from a join b on a.id = b.a_id");
        q.order = vec![("name".into(), false)];
        // MySQL：哪怕排序的不是重名列也会报 Duplicate column name
        let e = check_columns(Dialect::Mysql, &["id", "name", "id", "a_id"], &q).unwrap_err();
        assert!(e.contains("err.page_dup_mysql") && crate::errcode::plain(&e).contains("id"), "{e}");
        // 大小写不同也算重名
        assert!(check_columns(Dialect::Mysql, &["ID", "id"], &q).is_err());
        // PG / SQLite：不按重名列排序就没事
        assert!(check_columns(Dialect::Postgres, &["id", "name", "id"], &q).is_ok());
        q.order = vec![("id".into(), true)];
        let e = check_columns(Dialect::Postgres, &["id", "name", "id"], &q).unwrap_err();
        assert!(e.contains("err.page_dup_order"), "{e}");
        assert!(check_columns(Dialect::Sqlite, &["id", "name", "id"], &q).is_err());
        // PG 区分大小写：`ID` 和 `id` 是两列
        assert!(check_columns(Dialect::Postgres, &["ID", "id"], &q).is_ok());
    }

    #[test]
    fn duplicate_columns_are_fine_when_nothing_is_wrapped() {
        let q = q("select * from a join b");
        assert!(check_columns(Dialect::Mysql, &["id", "id"], &q).is_ok());
        let mut q2 = q.clone();
        q2.filter = Some("   ".into());
        assert!(check_columns(Dialect::Mysql, &["id", "id"], &q2).is_ok());
        // 没有重名列照常
        let mut q3 = q.clone();
        q3.limit = Some(10);
        assert!(check_columns(Dialect::Mysql, &["id", "name"], &q3).is_ok());
    }

    #[test]
    fn table_preview_defaults_to_100_rows() {
        assert_eq!(table_preview_sql("`db`.`t`"), "SELECT * FROM `db`.`t` LIMIT 100");
        assert_eq!(TABLE_PREVIEW_LIMIT, 100);
    }
}
