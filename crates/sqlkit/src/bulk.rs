//! 批量更新：把「当前结果里的所有行」的某一列统一改成一个值，生成 `UPDATE 表 SET 列 = 值 WHERE (…)`（#1 批量编辑）。
//!
//! 为什么单独测：这条语句会改很多行，范围算错就是事故。三个典型坑：
//! 1. 结果来自 `SELECT * FROM t WHERE a > 10`，只用过滤框的条件会改到界面上根本没显示的行——必须把基础查询自己的 WHERE 也带上；
//! 2. 基础查询带 `LIMIT`，界面只显示了一部分行，批量更新却会改全部符合条件的行——必须拒绝；
//! 3. 过滤框里的文字会被原样拼进 SQL：含分号、`--` 注释、`ORDER BY` 的内容会改变语句结构（注释还会吞掉后面的括号）——必须拒绝。
//!
//! 无 IO，无 UI 依赖。

use crate::dml::{literal, Lit};
use crate::lint::{self, Severity};
use crate::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BulkError {
    /// 基础查询带 LIMIT / OFFSET / FETCH / FOR：界面只显示了一部分行，批量更新会改到没显示的
    Limited,
    /// 基础查询给表起了别名：UPDATE 里没有这个别名，条件会引用不到
    Alias,
    /// 没有要改的列
    NoSet,
    /// 过滤框和基础查询都没有条件：这会改整张表，必须显式限定（要改全表可以写 `1=1`）
    NoScope,
    /// 过滤框的内容不是一个单独的条件表达式
    BadFilter,
    /// 基础查询里的 WHERE 无法安全复用
    BadBase,
}

/// 把注释替换成同样长度的空格（引号内的不动），字节位置保持不变。
fn blank_comments(sql: &str) -> String {
    let b = sql.as_bytes();
    let mut out = b.to_vec();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == q {
                        if b.get(i + 1) == Some(&q) {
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
                    out[i] = b' ';
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                let start = i;
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                for x in &mut out[start..i] {
                    if *x != b'\n' {
                        *x = b' ';
                    }
                }
            }
            _ => i += 1,
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| sql.to_string())
}

#[derive(Debug)]
struct Word {
    lower: String,
    start: usize,
    end: usize,
    depth: i32,
}

#[derive(Debug, Default)]
struct Scan {
    words: Vec<Word>,
    /// 引号外出现了分号
    semicolon: bool,
}

/// 扫描（调用前应先 blank_comments）：引号串、引用标识符里的内容不算词。
fn scan(sql: &str) -> Scan {
    let b = sql.as_bytes();
    let mut out = Scan::default();
    let (mut i, mut depth) = (0, 0i32);
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"' | b'`') => {
                i += 1;
                while i < b.len() {
                    if b[i] == q {
                        if b.get(i + 1) == Some(&q) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'(' => {
                depth += 1;
                i += 1;
            }
            b')' => {
                depth -= 1;
                i += 1;
            }
            b';' => {
                out.semicolon = true;
                i += 1;
            }
            c if c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80 => {
                let start = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] >= 0x80) {
                    i += 1;
                }
                out.words.push(Word { lower: sql[start..i].to_ascii_lowercase(), start, end: i, depth });
            }
            _ => i += 1,
        }
    }
    out
}

/// 顶层不允许出现的子句关键字：出现了说明这不是单独的条件表达式
const CLAUSES: &[&str] = &["order", "group", "having", "limit", "offset", "fetch", "for", "union", "intersect", "except", "returning", "window"];

/// 能不能原样拼进 `WHERE (…)`：单个条件表达式，没有分号、注释、顶层子句，引号括号配平。
fn valid_expr(d: Dialect, expr: &str) -> bool {
    if expr.trim().is_empty() || blank_comments(expr) != expr {
        return false;
    }
    let s = scan(expr);
    if s.semicolon || s.words.iter().any(|w| w.depth == 0 && CLAUSES.contains(&w.lower.as_str())) {
        return false;
    }
    !lint::lint(d, expr).iter().any(|f| f.severity == Severity::Error)
}

/// 从基础查询里取出它自己的 WHERE 表达式（没有则 None）。
/// 带 LIMIT / OFFSET / FETCH / FOR、或给表起了别名的查询不能批量更新。
/// 调用前应已用 `target::single_table` 确认是单表查询。
pub fn base_where(sql: &str) -> Result<Option<String>, BulkError> {
    let clean = blank_comments(sql);
    let s = scan(&clean);
    let top = |name: &str| s.words.iter().find(|w| w.depth == 0 && w.lower == name);
    if s.words.iter().any(|w| w.depth == 0 && matches!(w.lower.as_str(), "limit" | "offset" | "fetch" | "for")) {
        return Err(BulkError::Limited);
    }
    let Some(from) = top("from") else { return Err(BulkError::BadBase) };
    let stops = |w: &&Word| w.depth == 0 && w.start >= from.end && (w.lower == "where" || CLAUSES.contains(&w.lower.as_str()));
    let end_of_stmt = clean.trim_end().trim_end_matches(';').trim_end().len();
    let seg_end = s.words.iter().find(stops).map(|w| w.start).unwrap_or(end_of_stmt);
    // FROM 与 WHERE/下一子句之间只能是表名，多出来的就是别名
    if has_alias(&clean[from.end..seg_end]) {
        return Err(BulkError::Alias);
    }
    let Some(wh) = s.words.iter().find(|w| w.depth == 0 && w.start >= from.end && w.lower == "where") else { return Ok(None) };
    let wend = s.words.iter().find(|w| w.depth == 0 && w.start >= wh.end && CLAUSES.contains(&w.lower.as_str())).map(|w| w.start).unwrap_or(end_of_stmt);
    let expr = clean[wh.end..wend.max(wh.end)].trim();
    if expr.is_empty() {
        return Err(BulkError::BadBase);
    }
    Ok(Some(expr.to_string()))
}

/// `schema.table` / `"a"."b c"` 之后还有内容就是别名（`t o` / `t AS o`）
fn has_alias(seg: &str) -> bool {
    let b = seg.trim().as_bytes();
    let mut i = 0;
    loop {
        match b.get(i) {
            Some(&q @ (b'"' | b'`')) => {
                i += 1;
                while i < b.len() {
                    if b[i] == q {
                        if b.get(i + 1) == Some(&q) {
                            i += 2;
                            continue;
                        }
                        break;
                    }
                    i += 1;
                }
                i += 1;
            }
            Some(_) => {
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_' || b[i] == b'$' || b[i] >= 0x80) {
                    i += 1;
                }
            }
            None => return false,
        }
        if b.get(i) == Some(&b'.') {
            i += 1;
            continue;
        }
        return b[i.min(b.len())..].iter().any(|c| !c.is_ascii_whitespace() && *c != b';');
    }
}

/// 生成批量 UPDATE。`base_where` 是基础查询自己的条件，`filter` 是过滤框里的文字，二者 AND 起来；
/// 两者都没有时拒绝（会改整张表），要改全表请显式写 `1=1`。
pub fn build_bulk_update(d: Dialect, table_sql: &str, set: &[(&str, Lit)], base_where: Option<&str>, filter: &str) -> Result<String, BulkError> {
    if set.is_empty() {
        return Err(BulkError::NoSet);
    }
    let mut conds: Vec<&str> = vec![];
    if let Some(b) = base_where.map(str::trim).filter(|b| !b.is_empty()) {
        if !valid_expr(d, b) {
            return Err(BulkError::BadBase);
        }
        conds.push(b);
    }
    let f = filter.trim();
    if !f.is_empty() {
        if !valid_expr(d, f) {
            return Err(BulkError::BadFilter);
        }
        conds.push(f);
    }
    if conds.is_empty() {
        return Err(BulkError::NoScope);
    }
    let sets: Vec<String> = set.iter().map(|(c, v)| format!("{} = {}", d.quote_ident(c), literal(d, v))).collect();
    let wh: Vec<String> = conds.iter().map(|c| format!("({c})")).collect();
    Ok(format!("UPDATE {table_sql} SET {} WHERE {}", sets.join(", "), wh.join(" AND ")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use BulkError::*;

    const PG: Dialect = Dialect::Postgres;

    fn bw(sql: &str) -> Result<Option<String>, BulkError> {
        base_where(sql)
    }
    fn set() -> Vec<(&'static str, Lit)> {
        vec![("status", Lit::Text("done".into()))]
    }
    fn build(base: Option<&str>, filter: &str) -> Result<String, BulkError> {
        build_bulk_update(PG, "\"t\"", &set(), base, filter)
    }

    #[test]
    fn base_without_where_has_no_condition() {
        assert_eq!(bw("select * from t"), Ok(None));
        assert_eq!(bw("SELECT * FROM public.t;"), Ok(None));
        assert_eq!(bw("select * from \"My Table\" order by 1"), Ok(None));
    }

    #[test]
    fn base_where_is_extracted_up_to_the_next_clause() {
        assert_eq!(bw("select * from t where a = 1"), Ok(Some("a = 1".into())));
        assert_eq!(bw("select a from t WHERE a = 1 order by a"), Ok(Some("a = 1".into())));
        assert_eq!(bw("select * from t where a=1;"), Ok(Some("a=1".into())));
        assert_eq!(bw("select * from t where a = 1 and b = 2 order by a desc"), Ok(Some("a = 1 and b = 2".into())));
    }

    #[test]
    fn keywords_inside_strings_and_subqueries_do_not_split_the_condition() {
        assert_eq!(bw("select * from t where x = 'order by' order by 1"), Ok(Some("x = 'order by'".into())));
        assert_eq!(
            bw("select * from t where id in (select id from u where z = 1 order by 1) order by 1"),
            Ok(Some("id in (select id from u where z = 1 order by 1)".into()))
        );
        // 子查询里的 WHERE 不是顶层条件
        assert_eq!(bw("select * from t"), Ok(None));
    }

    #[test]
    fn comments_are_dropped_from_the_extracted_condition() {
        assert_eq!(bw("select * from t where a = 1 -- 只看一\n order by a"), Ok(Some("a = 1".into())));
        assert_eq!(bw("select * from t where /* x */ a = 1"), Ok(Some("a = 1".into())));
    }

    #[test]
    fn limited_results_are_refused() {
        assert_eq!(bw("select * from t limit 10"), Err(Limited));
        assert_eq!(bw("select * from t where a = 1 limit 5"), Err(Limited));
        assert_eq!(bw("select * from t order by a offset 3"), Err(Limited));
        assert_eq!(bw("select * from t fetch first 5 rows only"), Err(Limited));
        assert_eq!(bw("select * from t where a = 1 for update"), Err(Limited));
        // 子查询里的 LIMIT 不影响外层行数
        assert_eq!(bw("select * from t where id in (select id from u limit 3)"), Ok(Some("id in (select id from u limit 3)".into())));
    }

    #[test]
    fn aliased_tables_are_refused() {
        assert_eq!(bw("select * from t o where o.a = 1"), Err(Alias));
        assert_eq!(bw("select * from t as o"), Err(Alias));
        assert_eq!(bw("select * from public.t o"), Err(Alias));
        assert_eq!(bw("select * from \"My Table\" x where x.a = 1"), Err(Alias));
        assert_eq!(bw("select * from public.t where a = 1"), Ok(Some("a = 1".into())));
        assert_eq!(bw("select * from \"a b\".\"c d\" where a = 1"), Ok(Some("a = 1".into())));
    }

    #[test]
    fn build_combines_base_and_filter_with_and() {
        assert_eq!(build(Some("a > 10"), "b = 2").unwrap(), "UPDATE \"t\" SET \"status\" = 'done' WHERE (a > 10) AND (b = 2)");
        assert_eq!(build(None, "b = 2").unwrap(), "UPDATE \"t\" SET \"status\" = 'done' WHERE (b = 2)");
        assert_eq!(build(Some("a > 10"), "  ").unwrap(), "UPDATE \"t\" SET \"status\" = 'done' WHERE (a > 10)");
    }

    #[test]
    fn build_wraps_each_side_so_or_cannot_leak() {
        let sql = build(Some("a = 1 or a = 2"), "b = 3 or b = 4").unwrap();
        assert!(sql.ends_with("WHERE (a = 1 or a = 2) AND (b = 3 or b = 4)"), "{sql}");
    }

    #[test]
    fn build_refuses_to_touch_the_whole_table_implicitly() {
        assert_eq!(build(None, ""), Err(NoScope));
        assert_eq!(build(None, "   "), Err(NoScope));
        assert_eq!(build(Some("  "), ""), Err(NoScope));
        // 显式写 1=1 才是用户明确要改全表
        assert!(build(None, "1=1").is_ok());
    }

    #[test]
    fn build_needs_something_to_set() {
        assert_eq!(build_bulk_update(PG, "\"t\"", &[], None, "a = 1"), Err(NoSet));
    }

    #[test]
    fn build_rejects_filters_that_change_the_statement_shape() {
        for bad in [
            "a = 1; delete from t",
            "a = 1 -- 注释会吞掉右括号",
            "a = 1 /* x */",
            "a = 1 order by a",
            "a = 1 limit 5",
            "a = 1 group by a",
            "a = 1 union select 1",
            "a = 1 returning *",
            "a = 1)",
            "(a = 1",
            "a = 'oops",
        ] {
            assert_eq!(build(None, bad), Err(BadFilter), "{bad}");
        }
    }

    #[test]
    fn build_accepts_clauses_inside_subqueries_and_strings() {
        assert!(build(None, "id in (select id from u order by 1 limit 3)").is_ok());
        assert!(build(None, "note = 'a; b -- c order by'").is_ok());
        assert!(build(None, "name = 'it''s'").is_ok());
    }

    #[test]
    fn build_rejects_a_bad_base_condition_separately() {
        assert_eq!(build(Some("a = 1)"), "b = 2"), Err(BadBase));
    }

    #[test]
    fn build_quotes_and_escapes_values_per_dialect() {
        let s = [("note", Lit::Text("it's \\ ok".into()))];
        assert_eq!(build_bulk_update(Dialect::Mysql, "`t`", &s, None, "id > 0").unwrap(), "UPDATE `t` SET `note` = 'it''s \\\\ ok' WHERE (id > 0)");
        let n = [("a", Lit::Null), ("b", Lit::Int(5))];
        assert_eq!(build_bulk_update(PG, "\"t\"", &n, None, "1=1").unwrap(), "UPDATE \"t\" SET \"a\" = NULL, \"b\" = 5 WHERE (1=1)");
    }
}
