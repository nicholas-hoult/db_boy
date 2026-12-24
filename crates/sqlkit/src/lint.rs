//! SQL 诊断：在执行前扫出"会执行但多半不是你想要的"和"一定会报错"的写法（#1 SQL 诊断）。
//!
//! 为什么单独测：诊断的价值全在误报率。`SET a = NULL` 是合法赋值、`'it\'s'` 在 MySQL 里是一个字符串，
//! 一旦把它们当成问题标出来，用户很快就学会无视整个提示。所以每条规则都要有"不该报"的反例。
//! 只做词法级扫描（不解析语法树）：宁可漏报，不要误报。无 IO，无 UI 依赖。

use crate::Dialect;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    /// 一定会报错
    Error,
    /// 能执行但多半不是本意
    Warn,
    /// 性能 / 风格提示
    Hint,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// 原文中的字节范围
    pub start: usize,
    pub end: usize,
    pub severity: Severity,
    /// 稳定的规则代号，界面按它取译文：
    /// unterminated / paren_open / paren_close / trailing_comma / empty_in / eq_null / no_where / like_prefix
    pub code: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum T {
    Word,
    Num,
    Str,
    Ident,
    Op,
    Comma,
    Semi,
    LParen,
    RParen,
    Other,
}

#[derive(Clone, Copy, Debug)]
struct Tok {
    kind: T,
    start: usize,
    end: usize,
}

fn is_word_byte(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80
}

/// 词法扫描：注释不产生记号；字符串 / 引用标识符 / 美元引用各是一个记号。顺带收集"没闭合"的错误。
fn tokenize(d: Dialect, sql: &str, out: &mut Vec<Finding>) -> Vec<Tok> {
    let b = sql.as_bytes();
    let mysql = d == Dialect::Mysql;
    // 反斜杠转义和 `#` 注释 MySQL / ClickHouse 都有；美元引用只在 MySQL 以外的方言里认（沿用原行为）
    let lexical = d.backslash_escapes();
    let mut toks = Vec::new();
    let mut i = 0;
    let unterminated = |start: usize, out: &mut Vec<Finding>| {
        out.push(Finding { start, end: b.len(), severity: Severity::Error, code: "unterminated" });
    };
    while i < b.len() {
        let c = b[i];
        let start = i;
        match c {
            c if c.is_ascii_whitespace() => i += 1,
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'#' if lexical => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                loop {
                    if i + 1 >= b.len() {
                        unterminated(start, out);
                        i = b.len();
                        break;
                    }
                    if b[i] == b'*' && b[i + 1] == b'/' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            b'\'' | b'"' | b'`' => {
                let q = c;
                let backslash = lexical && q != b'`';
                i += 1;
                let mut closed = false;
                while i < b.len() {
                    if backslash && b[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if b[i] == q {
                        if b.get(i + 1) == Some(&q) {
                            i += 2;
                            continue;
                        }
                        i += 1;
                        closed = true;
                        break;
                    }
                    i += 1;
                }
                if !closed {
                    i = b.len();
                    unterminated(start, out);
                }
                toks.push(Tok { kind: if q == b'\'' { T::Str } else { T::Ident }, start, end: i });
            }
            // 标识符中间的 `$`（PG 允许 `a$b$`）不是美元引用的开头，否则后面整段都被当成字符串而漏掉诊断
            b'$' if !mysql && !(i > 0 && is_word_byte(b[i - 1])) => {
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                let tag_ok = j == i + 1 || !b[i + 1].is_ascii_digit();
                if b.get(j) == Some(&b'$') && tag_ok {
                    let delim = &sql[i..=j];
                    let body = j + 1;
                    let end = sql[body..].find(delim).map(|p| body + p + delim.len()).unwrap_or(b.len());
                    toks.push(Tok { kind: T::Str, start, end });
                    i = end;
                } else {
                    i += 1;
                    toks.push(Tok { kind: T::Other, start, end: i });
                }
            }
            c if is_word_byte(c) => {
                while i < b.len() && is_word_byte(b[i]) {
                    i += 1;
                }
                toks.push(Tok { kind: if c.is_ascii_digit() { T::Num } else { T::Word }, start, end: i });
            }
            b'=' | b'<' | b'>' | b'!' => {
                while i < b.len() && matches!(b[i], b'=' | b'<' | b'>' | b'!') {
                    i += 1;
                }
                toks.push(Tok { kind: T::Op, start, end: i });
            }
            b',' | b';' | b'(' | b')' => {
                i += 1;
                let kind = match c {
                    b',' => T::Comma,
                    b';' => T::Semi,
                    b'(' => T::LParen,
                    _ => T::RParen,
                };
                toks.push(Tok { kind, start, end: i });
            }
            _ => {
                // 其余单个字节（运算符、点号等）；非 ASCII 已在 is_word_byte 里吃掉，这里一定落在字符边界
                i += 1;
                toks.push(Tok { kind: T::Other, start, end: i });
            }
        }
    }
    toks
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Clause {
    /// WHERE / HAVING / ON / WHEN：这里的 `= NULL` 是比较
    Cond,
    Other,
}

fn lint_stmt(sql: &str, toks: &[Tok], out: &mut Vec<Finding>) {
    let word = |t: &Tok| sql[t.start..t.end].to_ascii_lowercase();
    let is_kw = |t: Option<&Tok>, kw: &str| t.is_some_and(|t| t.kind == T::Word && sql[t.start..t.end].eq_ignore_ascii_case(kw));
    let mut stack: Vec<(usize, Clause)> = Vec::new();
    let mut cl = Clause::Other;
    for (ix, t) in toks.iter().enumerate() {
        match t.kind {
            T::LParen => {
                if is_kw(ix.checked_sub(1).and_then(|p| toks.get(p)), "in") && toks.get(ix + 1).is_some_and(|n| n.kind == T::RParen) {
                    let inn = toks[ix - 1];
                    out.push(Finding { start: inn.start, end: toks[ix + 1].end, severity: Severity::Error, code: "empty_in" });
                }
                stack.push((t.start, cl));
                cl = Clause::Other;
            }
            T::RParen => match stack.pop() {
                Some((_, outer)) => cl = outer,
                None => out.push(Finding { start: t.start, end: t.end, severity: Severity::Error, code: "paren_close" }),
            },
            T::Comma => {
                let bad = match toks.get(ix + 1) {
                    None => true,
                    Some(n) if n.kind == T::RParen => true,
                    Some(n) if n.kind == T::Word => matches!(
                        word(n).as_str(),
                        "from" | "where" | "group" | "order" | "having" | "limit" | "offset" | "union" | "intersect" | "except" | "returning" | "window" | "fetch"
                    ),
                    _ => false,
                };
                if bad {
                    out.push(Finding { start: t.start, end: t.end, severity: Severity::Error, code: "trailing_comma" });
                }
            }
            T::Word => {
                let w = word(t);
                match w.as_str() {
                    "where" | "having" | "when" | "on" => cl = Clause::Cond,
                    "select" | "from" | "set" | "values" | "group" | "order" | "limit" | "returning" | "update" | "delete" | "insert" | "then" | "else" => cl = Clause::Other,
                    "like" | "ilike" => {
                        if let Some(n) = toks.get(ix + 1).filter(|n| n.kind == T::Str) {
                            let lit = &sql[n.start..n.end];
                            if lit.len() > 3 && lit.starts_with("'%") {
                                out.push(Finding { start: t.start, end: n.end, severity: Severity::Hint, code: "like_prefix" });
                            }
                        }
                    }
                    _ => {}
                }
            }
            T::Op => {
                let op = &sql[t.start..t.end];
                if cl == Clause::Cond && matches!(op, "=" | "<>" | "!=") && is_kw(toks.get(ix + 1), "null") {
                    out.push(Finding { start: t.start, end: toks[ix + 1].end, severity: Severity::Warn, code: "eq_null" });
                }
            }
            _ => {}
        }
    }
    for (pos, _) in stack {
        out.push(Finding { start: pos, end: pos + 1, severity: Severity::Error, code: "paren_open" });
    }
    no_where(sql, toks, out);
}

/// UPDATE / DELETE 没有顶层 WHERE。只看以 UPDATE / DELETE / WITH 开头的语句，括号里的 WHERE 不算。
fn no_where(sql: &str, toks: &[Tok], out: &mut Vec<Finding>) {
    let kw = |t: &Tok| sql[t.start..t.end].to_ascii_lowercase();
    let Some(first) = toks.first().filter(|t| t.kind == T::Word).map(kw) else { return };
    if !matches!(first.as_str(), "update" | "delete" | "with") {
        return;
    }
    let mut depth = 0i32;
    let mut verb: Option<&Tok> = None;
    let mut has_where = false;
    for t in toks {
        match t.kind {
            T::LParen => depth += 1,
            T::RParen => depth -= 1,
            T::Word if depth == 0 => match kw(t).as_str() {
                "update" | "delete" if verb.is_none() => verb = Some(t),
                // CTE 之后才是真正的语句：WITH ... SELECT / INSERT 不关心
                "select" | "insert" | "merge" if verb.is_none() => return,
                "where" => has_where = true,
                _ => {}
            },
            _ => {}
        }
    }
    if let (Some(v), false) = (verb, has_where) {
        out.push(Finding { start: v.start, end: v.end, severity: Severity::Warn, code: "no_where" });
    }
}

/// 扫描 `sql`，按位置排序返回全部发现。
pub fn lint(d: Dialect, sql: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    let toks = tokenize(d, sql, &mut out);
    for stmt in toks.split(|t| t.kind == T::Semi) {
        lint_stmt(sql, stmt, &mut out);
    }
    out.sort_by_key(|f| (f.start, f.end));
    out
}

/// 字节偏移 → (行, 列)，都从 1 开始，列按字符数。越界落到末尾。
pub fn line_col(sql: &str, off: usize) -> (usize, usize) {
    let mut end = off.min(sql.len());
    while !sql.is_char_boundary(end) {
        end -= 1;
    }
    let head = &sql[..end];
    let line = head.matches('\n').count() + 1;
    let col = head.rsplit('\n').next().map(|l| l.chars().count()).unwrap_or(0) + 1;
    (line, col)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes(d: Dialect, sql: &str) -> Vec<&'static str> {
        lint(d, sql).into_iter().map(|f| f.code).collect()
    }
    fn pg(sql: &str) -> Vec<&'static str> {
        codes(Dialect::Postgres, sql)
    }
    fn slice<'a>(sql: &'a str, f: &Finding) -> &'a str {
        &sql[f.start..f.end]
    }

    #[test]
    fn clean_sql_has_no_findings() {
        assert!(pg("SELECT a, b FROM t WHERE x = 1 AND y IS NULL ORDER BY a;").is_empty());
        assert!(pg("").is_empty());
        assert!(pg("-- 只有注释\n").is_empty());
    }

    #[test]
    fn equals_null_is_flagged_with_span_on_the_operator_and_null() {
        let sql = "SELECT * FROM t WHERE a = NULL";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "eq_null");
        assert_eq!(f[0].severity, Severity::Warn);
        assert_eq!(slice(sql, &f[0]), "= NULL");
    }

    #[test]
    fn dollar_inside_an_identifier_does_not_swallow_the_rest() {
        // PG 标识符里可以带 `$`：`a$b$` 不是美元引用的开头；原来后面整段被当成字符串，诊断全漏
        assert_eq!(pg("select a$b$ from t where c = null"), vec!["eq_null"]);
        // 真正的美元引用里的内容仍然不扫
        assert_eq!(pg("select $$ where c = null $$"), Vec::<&str>::new());
        assert_eq!(pg("select 1 where c = $q$ x $q$ and d = null"), vec!["eq_null"]);
    }

    #[test]
    fn not_equals_null_variants_are_flagged() {
        assert_eq!(pg("select 1 from t where a <> null"), vec!["eq_null"]);
        assert_eq!(pg("select 1 from t where a != NULL"), vec!["eq_null"]);
        assert_eq!(pg("select 1 from t join u on t.a = null"), vec!["eq_null"]);
        assert_eq!(pg("select 1 from t group by a having max(b) = null"), vec!["eq_null"]);
    }

    #[test]
    fn assigning_null_is_not_a_comparison() {
        assert!(pg("UPDATE t SET a = NULL WHERE id = 1").is_empty());
        assert!(pg("UPDATE t SET a = 1, b = NULL WHERE id = 1").is_empty());
        assert!(pg("INSERT INTO t (a) VALUES (NULL)").is_empty());
        assert!(pg("INSERT INTO t(a) VALUES (1) ON CONFLICT (a) DO UPDATE SET b = NULL").is_empty());
        assert!(codes(Dialect::Mysql, "INSERT INTO t(a) VALUES (1) ON DUPLICATE KEY UPDATE b = NULL").is_empty());
    }

    #[test]
    fn set_after_subquery_where_is_still_assignment() {
        // 子查询里的 WHERE 不能把状态带到外层的 `, b = NULL`
        assert!(pg("UPDATE t SET a = (SELECT x FROM y WHERE z = 1), b = NULL WHERE id = 2").is_empty());
    }

    #[test]
    fn null_safe_equals_and_is_null_are_fine() {
        assert!(codes(Dialect::Mysql, "select 1 from t where a <=> null").is_empty());
        assert!(pg("select 1 from t where a is null or b is not null").is_empty());
        assert!(pg("select 1 from t where a = 'NULL'").is_empty());
        assert!(pg("select 1 from t where a = nullif(b, 0)").is_empty());
    }

    #[test]
    fn update_and_delete_without_where() {
        let sql = "DELETE FROM t";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "no_where");
        assert_eq!(f[0].severity, Severity::Warn);
        assert_eq!(slice(sql, &f[0]), "DELETE");
        assert_eq!(pg("UPDATE t SET a = 1"), vec!["no_where"]);
        assert!(pg("UPDATE t SET a = 1 WHERE id = 2").is_empty());
        assert!(pg("DELETE FROM t WHERE id = 2").is_empty());
    }

    #[test]
    fn no_where_checks_each_statement_separately() {
        let sql = "DELETE FROM a WHERE x = 1; DELETE FROM b; UPDATE c SET y = 1 WHERE z = 2;";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(&sql[f[0].start..f[0].end + " FROM b".len()], "DELETE FROM b");
    }

    #[test]
    fn where_word_inside_string_or_comment_does_not_count() {
        assert_eq!(pg("DELETE FROM t -- where id = 1"), vec!["no_where"]);
        assert_eq!(pg("UPDATE t SET note = 'where am i'"), vec!["no_where"]);
    }

    #[test]
    fn where_inside_subquery_does_not_protect_the_outer_statement() {
        assert_eq!(pg("UPDATE t SET a = (SELECT x FROM y WHERE z = 1)"), vec!["no_where"]);
        assert_eq!(pg("WITH c AS (SELECT 1 WHERE true) DELETE FROM t"), vec!["no_where"]);
        // CTE 后面跟的是 SELECT / INSERT 时不关心
        assert!(pg("WITH c AS (SELECT 1) SELECT * FROM c").is_empty());
        assert!(pg("WITH c AS (SELECT 1) INSERT INTO t SELECT * FROM c").is_empty());
    }

    #[test]
    fn like_match_everything_is_not_a_hint() {
        assert!(pg("select 1 from t where a like '%'").is_empty());
    }

    #[test]
    fn select_is_never_no_where() {
        assert!(pg("SELECT * FROM t").is_empty());
    }

    #[test]
    fn unterminated_string_is_an_error_spanning_to_the_end() {
        let sql = "SELECT 'abc";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "unterminated");
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(slice(sql, &f[0]), "'abc");
    }

    #[test]
    fn unterminated_quoted_identifier_and_block_comment() {
        assert_eq!(pg("SELECT \"abc FROM t"), vec!["unterminated"]);
        assert_eq!(codes(Dialect::Mysql, "SELECT `abc FROM t"), vec!["unterminated"]);
        assert_eq!(pg("SELECT 1 /* oops"), vec!["unterminated"]);
    }

    #[test]
    fn doubled_quotes_are_escapes_not_terminators() {
        assert!(pg("SELECT 'it''s', \"a\"\"b\" FROM t").is_empty());
    }

    #[test]
    fn backslash_escape_only_in_mysql() {
        let sql = r"SELECT 'it\'s' FROM t";
        assert!(codes(Dialect::Mysql, sql).is_empty());
        // PG / SQLite 里反斜杠是普通字符：'it\' 结束，后面 s' 开了个没闭合的串
        assert_eq!(codes(Dialect::Postgres, sql), vec!["unterminated"]);
    }

    #[test]
    fn dollar_quoted_body_is_opaque() {
        let sql = "CREATE FUNCTION f() RETURNS int AS $$ BEGIN RETURN (1; END $$ LANGUAGE plpgsql";
        assert!(pg(sql).is_empty());
        assert!(pg("SELECT $tag$ it's ( $tag$").is_empty());
    }

    #[test]
    fn unclosed_and_extra_parens() {
        let sql = "SELECT (1 + 2 FROM t";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "paren_open");
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(slice(sql, &f[0]), "(");
        let sql = "SELECT 1) FROM t";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "paren_close");
        assert_eq!(slice(sql, &f[0]), ")");
    }

    #[test]
    fn parens_inside_strings_and_comments_are_ignored() {
        assert!(pg("SELECT '(' , ')' -- ((\n FROM t /* ) */").is_empty());
    }

    #[test]
    fn parens_are_balanced_per_statement() {
        // 第一条少一个右括号，不能被第二条的右括号"补上"
        assert_eq!(pg("SELECT (1; SELECT 2)"), vec!["paren_open", "paren_close"]);
    }

    #[test]
    fn trailing_comma_before_clause_keyword_or_close_paren() {
        let sql = "SELECT a, b, FROM t";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "trailing_comma");
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(slice(sql, &f[0]), ",");
        assert_eq!(pg("SELECT a FROM t ORDER BY a,"), vec!["trailing_comma"]);
        assert_eq!(pg("INSERT INTO t VALUES (1, 2,)"), vec!["trailing_comma"]);
        assert_eq!(pg("SELECT a FROM t GROUP BY a, HAVING count(*) > 1"), vec!["trailing_comma"]);
        assert_eq!(pg("UPDATE t SET a = 1, WHERE id = 2"), vec!["trailing_comma"]);
    }

    #[test]
    fn comma_followed_by_ordinary_token_is_fine() {
        assert!(pg("SELECT a, b FROM t, u WHERE t.x = u.x").is_empty());
        assert!(pg("SELECT a, -- 注释\n b FROM t").is_empty());
    }

    #[test]
    fn empty_in_list() {
        let sql = "SELECT 1 FROM t WHERE a IN ()";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "empty_in");
        assert_eq!(f[0].severity, Severity::Error);
        assert_eq!(slice(sql, &f[0]), "IN ()");
        assert_eq!(pg("select 1 from t where a not in ( )"), vec!["empty_in"]);
        assert!(pg("select 1 from t where a in (1)").is_empty());
        // 函数调用 `f()` 不是 IN
        assert!(pg("select min() from t").is_empty());
    }

    #[test]
    fn leading_wildcard_like_is_a_hint() {
        let sql = "SELECT * FROM t WHERE name LIKE '%abc'";
        let f = lint(Dialect::Postgres, sql);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].code, "like_prefix");
        assert_eq!(f[0].severity, Severity::Hint);
        assert_eq!(slice(sql, &f[0]), "LIKE '%abc'");
        assert_eq!(pg("select 1 from t where a ilike '_x'"), Vec::<&str>::new());
        assert!(pg("select 1 from t where a like 'abc%'").is_empty());
        assert!(pg("select 1 from t where a like b").is_empty());
    }

    #[test]
    fn findings_are_sorted_by_position() {
        let f = lint(Dialect::Postgres, "DELETE FROM t WHERE a = NULL OR b IN ()");
        let starts: Vec<usize> = f.iter().map(|x| x.start).collect();
        let mut sorted = starts.clone();
        sorted.sort();
        assert_eq!(starts, sorted);
        assert_eq!(f.len(), 2);
    }

    #[test]
    fn line_col_is_one_based_and_counts_chars() {
        assert_eq!(line_col("abc", 0), (1, 1));
        assert_eq!(line_col("abc", 2), (1, 3));
        assert_eq!(line_col("ab\ncd", 3), (2, 1));
        assert_eq!(line_col("ab\ncd", 4), (2, 2));
        // 中文按字符数，不按字节
        assert_eq!(line_col("你好x", "你好".len()), (1, 3));
        // 越界落到末尾
        assert_eq!(line_col("ab", 99), (1, 3));
    }
}
