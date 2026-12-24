/// 引用规则等方言差异；兼容协议的库（TiDB 等）复用对应方言。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dialect {
    Sqlite,
    Postgres,
    Mysql,
    /// 标识符 / 分页 / DDL 都和 PG 一样，区别在词法：字符串里反斜杠是转义、`#` 是行注释（见 [`Dialect::backslash_escapes`]）
    ClickHouse,
}

impl Dialect {
    /// `'…'` / `"…"` 里的反斜杠是转义字符（`'it\'s'` 是一个字符串）。MySQL 和 ClickHouse 是；PG / SQLite 里反斜杠是普通字符。
    /// 为什么重要：按 PG 规则给 ClickHouse 写字面量，以 `\` 结尾的文本会生成 `'abc\'`，字符串没闭合，后面的语句成了字符串的一部分（注入）。
    pub fn backslash_escapes(self) -> bool {
        matches!(self, Dialect::Mysql | Dialect::ClickHouse)
    }

    /// `#` 开头到行尾是注释（MySQL、ClickHouse）；PG 里 `#` 是按位异或。
    pub fn hash_comment(self) -> bool {
        matches!(self, Dialect::Mysql | Dialect::ClickHouse)
    }

    /// 标识符引用：PG/SQLite 用双引号，MySQL 用反引号；内部同种引号翻倍转义。
    pub fn quote_ident(self, name: &str) -> String {
        let q = match self {
            Dialect::Mysql => '`',
            _ => '"',
        };
        let mut out = String::with_capacity(name.len() + 2);
        out.push(q);
        for ch in name.chars() {
            if ch == q {
                out.push(q);
            }
            out.push(ch);
        }
        out.push(q);
        out
    }
}

// 为什么单独测：ClickHouse 以前借用 PG 方言，字符串字面量不转义反斜杠，
// 用户数据里以 `\` 结尾的文本会生成 `'abc\'`——字符串没闭合，后面的内容变成语句的一部分。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_rules_per_dialect() {
        assert!(Dialect::Mysql.backslash_escapes() && Dialect::ClickHouse.backslash_escapes());
        assert!(!Dialect::Postgres.backslash_escapes() && !Dialect::Sqlite.backslash_escapes());
        assert!(Dialect::Mysql.hash_comment() && Dialect::ClickHouse.hash_comment());
        assert!(!Dialect::Postgres.hash_comment() && !Dialect::Sqlite.hash_comment());
    }

    #[test]
    fn clickhouse_quotes_identifiers_like_postgres() {
        assert_eq!(Dialect::ClickHouse.quote_ident("a\"b"), "\"a\"\"b\"");
    }
}
