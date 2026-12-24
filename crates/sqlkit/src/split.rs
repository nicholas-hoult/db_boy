//! SQL 语句拆分。
//!
//! 为什么单独测：「执行全部」和「执行光标所在语句」依赖它。字符串/注释/`$$` 函数体里的分号
//! 被误切，表现为一条合法 SQL 被拆成两半、执行报语法错误，函数体被截断。

use crate::Dialect;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stmt {
    pub text: String,
    /// 在原文中的字节范围（含语句本身，不含结尾分号）
    pub start: usize,
    pub end: usize,
}

/// 扫描一遍，返回「语句内容」的字节范围。字符串/引用标识符/注释/美元引用内的分号不切分。
/// 不分方言（按 PG / SQLite 的规则）；知道连接引擎时用 [`split_for`]。
pub fn split(sql: &str) -> Vec<Stmt> {
    split_for(Dialect::Postgres, sql)
}

/// 按方言拆分。MySQL 与其它方言的区别：`'…'` / `"…"` 里反斜杠是转义（`'it\'s;x'` 是一个字符串），
/// `#` 开头到行尾是注释。不按方言切，MySQL 的这两种写法会把一条语句从中间切开，执行时报语法错。
pub fn split_for(d: Dialect, sql: &str) -> Vec<Stmt> {
    let mysql = d.backslash_escapes() && d.hash_comment();
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let (mut start, mut i) = (0usize, 0usize);
    let push = |s: usize, e: usize, out: &mut Vec<Stmt>| {
        let raw = &sql[s..e];
        if strip_comments_blank(raw, mysql) {
            return;
        }
        let lead = raw.len() - raw.trim_start().len();
        let text = raw.trim();
        out.push(Stmt { text: text.to_string(), start: s + lead, end: s + lead + text.len() });
    };
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' | b'`' => {
                let q = b[i];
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
            // 标识符中间的 `$`（PG 允许 `a$b$`）不是美元引用的开头
            b'$' if i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_') => i += 1,
            b'$' => {
                // $tag$ ... $tag$
                let mut j = i + 1;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                if j < b.len() && b[j] == b'$' && !(j > i + 1 && b[i + 1].is_ascii_digit()) {
                    let tag = &sql[i..=j];
                    match sql[j + 1..].find(tag) {
                        Some(p) => i = j + 1 + p + tag.len(),
                        None => i = b.len(),
                    }
                } else {
                    i += 1;
                }
            }
            b';' => {
                push(start, i, &mut out);
                i += 1;
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < b.len() {
        push(start, b.len().min(sql.len()), &mut out);
    }
    out
}

/// 去掉注释后是否全是空白
fn strip_comments_blank(s: &str, mysql: bool) -> bool {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            c if c.is_ascii_whitespace() => i += 1,
            b'#' if mysql => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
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
            _ => return false,
        }
    }
    true
}

/// 返回包含字节偏移 `cursor` 的语句；光标在两条语句之间时取前一条。
pub fn at_cursor(sql: &str, cursor: usize) -> Option<Stmt> {
    at_cursor_for(Dialect::Postgres, sql, cursor)
}

/// [`at_cursor`] 的按方言版本，拆分规则见 [`split_for`]。
pub fn at_cursor_for(d: Dialect, sql: &str, cursor: usize) -> Option<Stmt> {
    let stmts = split_for(d, sql);
    let mut best: Option<&Stmt> = None;
    for s in &stmts {
        if s.start <= cursor {
            best = Some(s);
        } else {
            break;
        }
    }
    best.or(stmts.first()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(sql: &str) -> Vec<String> {
        split(sql).into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn basic_split_and_trim() {
        assert_eq!(texts("select 1; select 2;\n  select 3"), vec!["select 1", "select 2", "select 3"]);
    }

    #[test]
    fn semicolon_in_string_and_ident() {
        assert_eq!(texts("select 'a;b'; select \"c;d\""), vec!["select 'a;b'", "select \"c;d\""]);
        assert_eq!(texts("select 'it''s;ok'; select 1"), vec!["select 'it''s;ok'", "select 1"]);
        assert_eq!(texts("select `a;b`; select 1"), vec!["select `a;b`", "select 1"]);
    }

    #[test]
    fn semicolon_in_comments() {
        assert_eq!(texts("select 1 -- a;b\n; select 2"), vec!["select 1 -- a;b", "select 2"]);
        assert_eq!(texts("select /* ; */ 1; select 2"), vec!["select /* ; */ 1", "select 2"]);
    }

    #[test]
    fn dollar_quoted_body() {
        let sql = "create function f() returns int as $$ begin; return 1; end; $$ language plpgsql; select 2";
        let t = texts(sql);
        assert_eq!(t.len(), 2);
        assert!(t[0].starts_with("create function") && t[0].ends_with("plpgsql"));
        let tagged = "do $body$ select ';' $body$; select 3";
        assert_eq!(texts(tagged), vec!["do $body$ select ';' $body$", "select 3"]);
    }

    #[test]
    fn dollar_inside_an_identifier_does_not_open_a_quote() {
        // PG 标识符里可以带 `$`：`a$b$` 是列名，不是 `$b$` 引用的开头，后面的分号照常切分
        assert_eq!(texts("select 1 as a$b$; select 2"), vec!["select 1 as a$b$", "select 2"]);
        assert_eq!(texts("select x$1, y$1 from t; select 2"), vec!["select x$1, y$1 from t", "select 2"]);
        // 真正的美元引用不受影响（前面是空白 / 括号 / 等号）
        assert_eq!(texts("select($$a;b$$); select 2"), vec!["select($$a;b$$)", "select 2"]);
    }

    #[test]
    fn empty_and_comment_only_are_dropped() {
        assert!(texts("  ;; \n ").is_empty());
        assert!(texts("-- only a comment\n").is_empty());
    }

    #[test]
    fn ranges_point_into_original() {
        let sql = "select 1;  select 2";
        let s = split(sql);
        assert_eq!(&sql[s[1].start..s[1].end], "select 2");
    }

    fn texts_for(d: Dialect, sql: &str) -> Vec<String> {
        split_for(d, sql).into_iter().map(|s| s.text).collect()
    }

    #[test]
    fn mysql_backslash_escape_keeps_the_string_whole() {
        let sql = r"insert into t values ('it\'s;x'); select 2";
        assert_eq!(texts_for(Dialect::Mysql, sql), vec![r"insert into t values ('it\'s;x')", "select 2"]);
        assert_eq!(texts_for(Dialect::Mysql, r#"select "a\";b"; select 2"#), vec![r#"select "a\";b""#, "select 2"]);
        // 反斜杠结尾的字符串：`'\\'` 是一个反斜杠，后面的分号照常切
        assert_eq!(texts_for(Dialect::Mysql, r"select '\\'; select 2"), vec![r"select '\\'", "select 2"]);
        // 反引号里没有反斜杠转义
        assert_eq!(texts_for(Dialect::Mysql, r"select `a\`; select 2"), vec![r"select `a\`", "select 2"]);
        // PG / SQLite 里反斜杠是普通字符：`'a\'` 已经结束
        assert_eq!(texts_for(Dialect::Postgres, r"select 'a\'; select 2"), vec![r"select 'a\'", "select 2"]);
        assert_eq!(texts(r"select 'a\'; select 2"), vec![r"select 'a\'", "select 2"]);
    }

    #[test]
    fn clickhouse_splits_like_mysql_for_backslash_and_hash() {
        assert_eq!(texts_for(Dialect::ClickHouse, r"select 'it\'s;x'; select 2"), vec![r"select 'it\'s;x'", "select 2"]);
        assert_eq!(texts_for(Dialect::ClickHouse, "select 1 # a;b\n; select 2"), vec!["select 1 # a;b", "select 2"]);
    }

    #[test]
    fn mysql_hash_comment() {
        assert_eq!(texts_for(Dialect::Mysql, "select 1 # a;b\n; select 2"), vec!["select 1 # a;b", "select 2"]);
        // 只有 `#` 注释的一段不当成语句（否则 MySQL 报 Query was empty）
        assert_eq!(texts_for(Dialect::Mysql, "select 1;\n# 备注\n"), vec!["select 1"]);
        // 字符串里的 `#` 不是注释
        assert_eq!(texts_for(Dialect::Mysql, "select '#'; select 2"), vec!["select '#'", "select 2"]);
        // 其它方言里 `#` 不是注释（PG 的 `#` 是按位异或）
        assert_eq!(texts_for(Dialect::Postgres, "select 1 # 2; select 3"), vec!["select 1 # 2", "select 3"]);
    }

    #[test]
    fn mysql_cursor_uses_the_dialect() {
        let sql = r"select 'a\';b'; select 2";
        assert_eq!(at_cursor_for(Dialect::Mysql, sql, 3).unwrap().text, r"select 'a\';b'");
        assert_eq!(at_cursor_for(Dialect::Mysql, sql, sql.len()).unwrap().text, "select 2");
    }

    #[test]
    fn cursor_picks_statement() {
        let sql = "select 1;\nselect 2;\nselect 3";
        assert_eq!(at_cursor(sql, 2).unwrap().text, "select 1");
        assert_eq!(at_cursor(sql, 12).unwrap().text, "select 2");
        // 光标停在第一条结尾分号之后的换行上 → 取前一条
        assert_eq!(at_cursor(sql, 9).unwrap().text, "select 1");
        assert_eq!(at_cursor(sql, sql.len()).unwrap().text, "select 3");
        assert!(at_cursor("   ", 1).is_none());
    }
}
