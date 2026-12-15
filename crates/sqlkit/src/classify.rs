//! 语句分类，用于访问模式（只读/读写/完全）拦截与破坏性操作确认。
//!
//! 为什么单独测：只读连接上漏拦一条 DELETE 就是事故；反过来把 `select` 误判为写入，
//! 用户在只读连接上什么都查不了。

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// SELECT / SHOW / EXPLAIN / DESCRIBE / PRAGMA(读) / VALUES / WITH ... SELECT
    Read,
    /// INSERT / UPDATE / DELETE / MERGE / REPLACE（带 WHERE 的）
    Write,
    /// CREATE / ALTER / RENAME 等结构变更
    Ddl,
    /// DROP / TRUNCATE，以及没有 WHERE 的 UPDATE / DELETE —— 需二次确认
    Destructive,
    Other,
}

/// 去掉前导空白与注释，并把字符串/引用内容抹成空格后，按首个关键字分类。
pub(crate) fn strip_literals(sql: &str) -> String {
    let b = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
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
                out.push(' ');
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
                out.push(' ');
            }
            _ => {
                // 按字符推进：`b[i] as char` 会把 UTF-8 的每个字节当成一个 Latin-1 字符，
                // 中文 / 日文标识符被拆成乱码（补全认不出 `订单`，长度也和原文对不上）
                let ch = sql[i..].chars().next().unwrap_or(' ');
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn sanitize(sql: &str) -> String {
    strip_literals(sql).to_ascii_lowercase()
}

/// 语句的第一个关键字（小写，忽略前导注释）；空语句返回空串。
pub fn leading_keyword(sql: &str) -> String {
    words(&sanitize(sql)).first().map(|w| w.to_string()).unwrap_or_default()
}

fn words(s: &str) -> Vec<&str> {
    s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).filter(|w| !w.is_empty()).collect()
}

pub fn classify(sql: &str) -> Kind {
    let clean = sanitize(sql);
    let w = words(&clean);
    let Some(&first) = w.first() else { return Kind::Other };
    // WITH：看括号外的最终语句关键字
    let head = if first == "with" {
        let mut depth = 0i32;
        let last = "select";
        let mut cur = String::new();
        let mut found = None;
        for ch in clean.chars().chain(std::iter::once(' ')) {
            match ch {
                '(' => depth += 1,
                ')' => depth -= 1,
                c if c.is_ascii_alphanumeric() || c == '_' => {
                    if depth == 0 {
                        cur.push(c)
                    }
                }
                _ => {
                    if !cur.is_empty() {
                        if matches!(cur.as_str(), "select" | "insert" | "update" | "delete" | "merge" | "values") {
                            found = Some(cur.clone());
                            break;
                        }
                        cur.clear();
                    }
                }
            }
        }
        // 返回 &'static str：原来对每次 WITH 查询都 Box::leak 一个字符串，用一天泄漏一天
        match found.as_deref() {
            Some("insert") => "insert",
            Some("update") => "update",
            Some("delete") => "delete",
            Some("merge") => "merge",
            Some("values") => "values",
            _ => last,
        }
    } else {
        first
    };
    let has_where = w.contains(&"where");
    match head {
        "select" | "show" | "explain" | "describe" | "desc" | "values" | "pragma" | "table" => Kind::Read,
        "insert" | "replace" | "merge" | "upsert" => Kind::Write,
        "update" | "delete" => {
            if has_where { Kind::Write } else { Kind::Destructive }
        }
        "drop" | "truncate" => Kind::Destructive,
        "create" | "alter" | "rename" | "comment" | "grant" | "revoke" => Kind::Ddl,
        _ => Kind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads() {
        for s in ["select 1", "  SELECT * from t", "show tables", "explain select 1", "values (1)", "describe t", "pragma table_info(t)"] {
            assert_eq!(classify(s), Kind::Read, "{s}");
        }
    }

    #[test]
    fn leading_comments_are_skipped() {
        assert_eq!(classify("-- hi\n/* x */ select 1"), Kind::Read);
        assert_eq!(classify("/* select */ delete from t where id=1"), Kind::Write);
    }

    #[test]
    fn cte_follows_final_statement() {
        assert_eq!(classify("with a as (select 1) select * from a"), Kind::Read);
        assert_eq!(classify("with a as (select 1) delete from t where id in (select * from a)"), Kind::Write);
    }

    #[test]
    fn writes_with_where() {
        assert_eq!(classify("insert into t values (1)"), Kind::Write);
        assert_eq!(classify("update t set a=1 where id=2"), Kind::Write);
        assert_eq!(classify("delete from t where id=2"), Kind::Write);
    }

    #[test]
    fn missing_where_is_destructive() {
        assert_eq!(classify("update t set a=1"), Kind::Destructive);
        assert_eq!(classify("delete from t"), Kind::Destructive);
        // 字符串里的 where 不算
        assert_eq!(classify("delete from t -- where"), Kind::Destructive);
        assert_eq!(classify("update t set a='where'"), Kind::Destructive);
    }

    #[test]
    fn drop_truncate_destructive_ddl_is_ddl() {
        assert_eq!(classify("drop table t"), Kind::Destructive);
        assert_eq!(classify("TRUNCATE t"), Kind::Destructive);
        assert_eq!(classify("create table t(a int)"), Kind::Ddl);
        assert_eq!(classify("alter table t add b int"), Kind::Ddl);
    }

    #[test]
    fn unknown_is_other() {
        assert_eq!(classify("vacuum"), Kind::Other);
        assert_eq!(classify(""), Kind::Other);
    }
    #[test]
    fn strip_literals_keeps_non_ascii_text_intact() {
        // 原来逐字节转成 Latin-1 字符：`名字` 变成乱码，长度也变了
        assert_eq!(strip_literals("select 名字 -- c\n from 表"), "select 名字 \n from 表");
        assert_eq!(strip_literals("select 'x' , 名 from t"), "select   , 名 from t");
    }
}
