//! SQL 格式化：关键字大写、主要子句换行、SELECT 列表与 AND/OR 缩进。
//!
//! 为什么单独测：格式化会改写用户的 SQL。字符串/注释内的内容被改动、括号内被拆行、
//! 函数调用多出空格（`count (*)`）、或者二次格式化结果不同（不幂等），用户都会直接看到。

use crate::dialect::Dialect;

#[derive(Clone, Debug, PartialEq)]
enum T {
    Word(String),
    Str(String),
    Ident(String),
    LineComment(String),
    BlockComment(String),
    Sym(String),
}

#[derive(Clone, Debug)]
struct Tok {
    t: T,
    /// 源码里紧贴前一个 token（中间没有空白）
    glued: bool,
}

const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "IN", "IS", "NULL", "AS", "ON", "JOIN", "INNER", "OUTER", "LEFT", "RIGHT", "FULL", "CROSS", "NATURAL", "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "UNION", "ALL", "INTERSECT", "EXCEPT",
    "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "DISTINCT", "LIKE", "ILIKE", "BETWEEN", "EXISTS", "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC", "CREATE", "TABLE", "ALTER", "DROP", "INDEX", "UNIQUE", "VIEW", "IF", "ANY", "USING",
    "PRIMARY", "KEY", "DEFAULT", "TRUE", "FALSE", "WITH", "RETURNING", "TRUNCATE", "ADD", "COLUMN",
];

/// 多字符运算符（长的在前）。拆成单个符号后中间会被插空格：`->>` 变成 `-> >`、`<<` 变成 `< <`，语义就变了。
const MULTI_OPS: &[&str] = &[
    "->>", "#>>", "<=>", "!~*", "<=", ">=", "<>", "!=", "||", "::", "->", "=>", "<<", ">>", "@>", "#>", ":=", "&&", "!~", "~*",
];

fn multi_op(ch: &[char], i: usize) -> Option<&'static str> {
    let s: String = ch[i..(i + 3).min(ch.len())].iter().collect();
    MULTI_OPS.iter().copied().find(|op| s.starts_with(*op))
}

fn tokenize(d: Dialect, sql: &str) -> Vec<Tok> {
    let ch: Vec<char> = sql.chars().collect();
    let mut out = vec![];
    let mut i = 0;
    let mut glued = true;
    while i < ch.len() {
        let c = ch[i];
        if c.is_whitespace() {
            glued = false;
            i += 1;
            continue;
        }
        let start = i;
        let t = if c == '\'' || c == '"' || c == '`' {
            // 反斜杠是转义：MySQL / ClickHouse 的 '…' 和 "…"（反引号标识符里不转义）；PG 只有 E'…'：`E'it\'s'` 是一个完整的字符串
            let pg_e_string = c == '\'' && start > 0 && matches!(ch[start - 1], 'e' | 'E') && (start < 2 || !(ch[start - 2].is_alphanumeric() || matches!(ch[start - 2], '_' | '$' | '@' | '#')));
            let escapes = (d.backslash_escapes() && c != '`') || pg_e_string;
            i += 1;
            while i < ch.len() {
                if escapes && ch[i] == '\\' {
                    i += 2;
                    continue;
                }
                if ch[i] == c {
                    if ch.get(i + 1) == Some(&c) {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i = (i + 1).min(ch.len());
            let s: String = ch[start..i].iter().collect();
            if c == '\'' { T::Str(s) } else { T::Ident(s) }
        } else if c == '-' && ch.get(i + 1) == Some(&'-') {
            while i < ch.len() && ch[i] != '\n' {
                i += 1;
            }
            T::LineComment(ch[start..i].iter().collect::<String>().trim_end().to_string())
        } else if c == '#' && d.hash_comment() {
            // MySQL / ClickHouse：`#` 到行尾是注释（PG 里 `#` 是运算符，不走这里）
            while i < ch.len() && ch[i] != '\n' {
                i += 1;
            }
            T::LineComment(ch[start..i].iter().collect::<String>().trim_end().to_string())
        } else if c == '/' && ch.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < ch.len() && !(ch[i] == '*' && ch[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(ch.len());
            T::BlockComment(ch[start..i].iter().collect())
        } else if c == '$' && ch.get(i + 1).is_some_and(|n| *n == '$' || n.is_alphabetic() || *n == '_') {
            // 美元引用 $tag$ ... $tag$
            let mut j = i + 1;
            while j < ch.len() && (ch[j].is_alphanumeric() || ch[j] == '_') {
                j += 1;
            }
            if ch.get(j) == Some(&'$') {
                let tag: String = ch[i..=j].iter().collect();
                let rest: String = ch[j + 1..].iter().collect();
                let end = rest.find(&tag).map(|p| rest[..p].chars().count() + tag.chars().count());
                i = j + 1 + end.unwrap_or(ch.len() - j - 1);
                T::Str(ch[start..i.min(ch.len())].iter().collect())
            } else {
                i += 1;
                T::Sym("$".into())
            }
        } else if let Some(op) = multi_op(&ch, i) {
            // 要在词之前判断：`@>`、`#>>` 的首字符也是词字符
            i += op.len();
            T::Sym(op.to_string())
        } else if c.is_alphanumeric() || c == '_' || c == '$' || c == '@' || c == '#' {
            // 词中间的 `@` / `#` 若是运算符开头（`j#>>'{a}'`、`tags@>'{x}'`），词到此为止
            while i < ch.len() && (ch[i].is_alphanumeric() || ch[i] == '_' || ch[i] == '$' || (matches!(ch[i], '@' | '#') && multi_op(&ch, i).is_none() && !(ch[i] == '#' && d.hash_comment()))) {
                i += 1;
            }
            // 科学计数法 `1e-5` / `2.5E+3`（`.` 后面那段是 `5E`）：指数的正负号属于数字，拆开会被插空格变成 `1e - 5`
            let w = &ch[start..i];
            let mantissa_e = w.len() >= 2 && matches!(w[w.len() - 1], 'e' | 'E') && w[..w.len() - 1].iter().all(|c| c.is_ascii_digit());
            if mantissa_e && matches!(ch.get(i), Some(&('+' | '-'))) && ch.get(i + 1).is_some_and(|c| c.is_ascii_digit()) {
                i += 1;
                while i < ch.len() && ch[i].is_ascii_digit() {
                    i += 1;
                }
            }
            T::Word(ch[start..i].iter().collect())
        } else {
            i += 1;
            T::Sym(c.to_string())
        };
        out.push(Tok { t, glued });
        glued = true;
    }
    out
}

fn upper(w: &str) -> String {
    w.to_ascii_uppercase()
}

fn is_kw(w: &str) -> bool {
    KEYWORDS.contains(&upper(w).as_str())
}

fn word_up(t: &Tok) -> Option<String> {
    if let T::Word(w) = &t.t { Some(upper(w)) } else { None }
}

fn format_one(d: Dialect, sql: &str) -> String {
    let toks = tokenize(d, sql);
    if toks.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let (mut depth, mut clause) = (0i32, String::new());
    let mut between = false;
    let mut force_nl = false;
    let mut at_line_start = true;
    let mut prev_word_up = String::new();
    for (i, tok) in toks.iter().enumerate() {
        let prev = if i > 0 { Some(&toks[i - 1]) } else { None };
        let next = toks.get(i + 1);
        let up = word_up(tok);
        let mut nl: Option<&str> = if force_nl { Some("\n") } else { None };
        let mut is_modifier = false;
        if depth == 0 {
            if let Some(u) = up.as_deref() {
                let next_up = next.and_then(word_up).unwrap_or_default();
                let prev_is_mod = prev.and_then(word_up).is_some_and(|p| matches!(p.as_str(), "LEFT" | "RIGHT" | "INNER" | "OUTER" | "FULL" | "CROSS" | "NATURAL"));
                match u {
                    "SELECT" | "WHERE" | "HAVING" | "LIMIT" | "OFFSET" | "UNION" | "INTERSECT" | "EXCEPT" | "VALUES" | "SET" if i > 0 => nl = Some("\n"),
                    "FROM" if i > 0 && prev_word_up != "DELETE" => nl = Some("\n"),
                    "GROUP" | "ORDER" if next_up == "BY" && i > 0 => nl = Some("\n"),
                    "JOIN" if !prev_is_mod => nl = Some("\n"),
                    "LEFT" | "RIGHT" | "INNER" | "OUTER" | "FULL" | "CROSS" | "NATURAL" if matches!(next_up.as_str(), "JOIN" | "OUTER" | "INNER" | "LEFT" | "RIGHT") => {
                        is_modifier = true;
                        if !prev_is_mod {
                            nl = Some("\n");
                        }
                    }
                    "AND" | "OR" if matches!(clause.as_str(), "WHERE" | "HAVING") => {
                        if u == "AND" && between {
                            between = false;
                        } else {
                            nl = Some("\n  ");
                        }
                    }
                    "BETWEEN" => between = true,
                    _ => {}
                }
                let _ = is_modifier;
                if matches!(u, "SELECT" | "FROM" | "WHERE" | "HAVING" | "SET" | "VALUES") {
                    clause = u.to_string();
                } else if matches!(u, "GROUP" | "ORDER" | "LIMIT" | "OFFSET" | "UNION") {
                    clause = u.to_string();
                }
            }
        }
        force_nl = false;
        let is_comma = matches!(&tok.t, T::Sym(s) if s == ",");
        if is_comma && depth == 0 && matches!(clause.as_str(), "SELECT" | "SET") {
            out.push_str(",\n  ");
            at_line_start = true;
            continue_after(&mut prev_word_up, tok);
            continue;
        }
        // 缩进/空格
        if let Some(n) = nl {
            if !out.is_empty() {
                out.push_str(n);
            }
        } else if !at_line_start && !out.is_empty() {
            let prev_t = prev.map(|p| &p.t);
            let cur_sym = if let T::Sym(s) = &tok.t { Some(s.as_str()) } else { None };
            let prev_sym = if let Some(T::Sym(s)) = prev_t { Some(s.as_str()) } else { None };
            let no_space = matches!(cur_sym, Some("," | ")" | ";" | "." | "::"))
                || matches!(prev_sym, Some("(" | "." | "::"))
                || (cur_sym == Some("(") && tok.glued && matches!(prev_t, Some(T::Word(w)) if !is_kw(w)))
                || (cur_sym == Some("(") && tok.glued && matches!(prev_t, Some(T::Ident(_))))
                // 带前缀的字符串字面量 X'FF' / E'\n' / B'101' / N'中'：前缀和引号之间不能有空格，否则前缀变成列名或类型名
                || (matches!(tok.t, T::Str(_)) && tok.glued && matches!(prev_t, Some(T::Word(w)) if matches!(w.as_str(), "X" | "x" | "E" | "e" | "B" | "b" | "N" | "n")));
            if !no_space {
                out.push(' ');
            }
        }
        at_line_start = false;
        match &tok.t {
            T::Word(w) => {
                let u = upper(w);
                let kw = is_kw(w) || (matches!(u.as_str(), "LEFT" | "RIGHT" | "FULL" | "CROSS" | "NATURAL") && up.is_some() && next.is_some_and(|n| word_up(n).is_some_and(|x| matches!(x.as_str(), "JOIN" | "OUTER" | "INNER" | "LEFT" | "RIGHT"))));
                out.push_str(if kw { &u } else { w });
                prev_word_up = u;
            }
            T::Str(s) | T::Ident(s) | T::BlockComment(s) => {
                out.push_str(s);
                prev_word_up.clear();
            }
            T::LineComment(s) => {
                out.push_str(s);
                force_nl = true;
                prev_word_up.clear();
            }
            T::Sym(s) => {
                match s.as_str() {
                    "(" => depth += 1,
                    ")" => depth -= 1,
                    _ => {}
                }
                let spaced = matches!(
                    s.as_str(),
                    "=" | "<" | ">" | "<=" | ">=" | "<>" | "!=" | "||" | "+" | "/" | "->" | "=>" | "->>" | "#>" | "#>>" | "@>" | "<=>" | "<<" | ">>" | ":=" | "&&" | "!~" | "~*" | "!~*"
                );
                if spaced && !out.ends_with(' ') && !out.ends_with('\n') {
                    out.push(' ');
                }
                out.push_str(s);
                if spaced {
                    out.push(' ');
                    at_line_start = true; // 下一个 token 不再加空格
                }
                prev_word_up.clear();
            }
        }
    }
    out.trim_end().to_string()
}

fn continue_after(prev_word_up: &mut String, _tok: &Tok) {
    prev_word_up.clear();
}

/// 格式化（可含多条语句，语句之间空一行，每条以分号结尾）。按 PG 词法，等价于 `format_for(Dialect::Postgres, sql)`。
pub fn format(sql: &str) -> String {
    format_for(Dialect::Postgres, sql)
}

/// 按方言格式化。MySQL / ClickHouse：`'…'` / `"…"` 里反斜杠是转义、`#` 到行尾是注释，
/// 不认的话字符串 / 注释里的关键字会被大写、断行，注释后面的文字还会变成代码。
pub fn format_for(d: Dialect, sql: &str) -> String {
    let stmts = crate::split::split_for(d, sql);
    let mut parts = vec![];
    for s in stmts {
        let f = format_one(d, &s.text);
        if f.is_empty() {
            continue;
        }
        // 末尾是行注释时不能再接分号（会被注释吞掉）
        if f.lines().last().is_some_and(|l| l.contains("--") || (d.hash_comment() && l.contains('#'))) && matches!(tokenize(d, &s.text).last().map(|t| &t.t), Some(T::LineComment(_))) {
            parts.push(format!("{f}\n"));
        } else {
            parts.push(format!("{f};\n"));
        }
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{format, format_for};
    use crate::dialect::Dialect;

    #[test]
    fn select_clauses_on_their_own_lines() {
        assert_eq!(format("select a,b from t where x=1 order by a"), "SELECT a,\n  b\nFROM t\nWHERE x = 1\nORDER BY a;\n");
    }

    #[test]
    fn and_or_are_indented_under_where() {
        assert_eq!(format("select * from t where a=1 and b=2 or c=3"), "SELECT *\nFROM t\nWHERE a = 1\n  AND b = 2\n  OR c = 3;\n");
    }

    #[test]
    fn joins_start_new_lines_including_modifiers() {
        let out = format("select * from a left outer join b on a.id=b.id inner join c on c.id=b.id");
        assert_eq!(out, "SELECT *\nFROM a\nLEFT OUTER JOIN b ON a.id = b.id\nINNER JOIN c ON c.id = b.id;\n");
    }

    #[test]
    fn group_having_limit() {
        let out = format("select k, count(*) from t group by k having count(*) > 1 limit 10 offset 5");
        assert_eq!(out, "SELECT k,\n  count(*)\nFROM t\nGROUP BY k\nHAVING count(*) > 1\nLIMIT 10\nOFFSET 5;\n");
    }

    #[test]
    fn strings_comments_and_quoted_idents_are_untouched() {
        let out = format("select 'select from where', \"from\" , `order` from t -- trailing select\n");
        assert!(out.contains("'select from where'"), "{out}");
        assert!(out.contains("\"from\""), "{out}");
        assert!(out.contains("`order`"), "{out}");
        assert!(out.contains("-- trailing select"), "{out}");
    }

    #[test]
    fn insert_and_update() {
        assert_eq!(format("insert into t (a,b) values (1,'x')"), "INSERT INTO t (a, b)\nVALUES (1, 'x');\n");
        assert_eq!(format("update t set a=1,b=2 where id=3"), "UPDATE t\nSET a = 1,\n  b = 2\nWHERE id = 3;\n");
        assert_eq!(format("delete from t where id=1"), "DELETE FROM t\nWHERE id = 1;\n");
    }

    #[test]
    fn subquery_stays_inline() {
        let out = format("select * from t where id in (select id from u where x=1)");
        assert_eq!(out, "SELECT *\nFROM t\nWHERE id IN (SELECT id FROM u WHERE x = 1);\n");
    }

    #[test]
    fn function_calls_have_no_space_before_paren() {
        assert!(format("select coalesce(a,0),max(b) from t").contains("coalesce(a, 0)"));
    }

    #[test]
    fn multiple_statements_are_separated_by_blank_line() {
        assert_eq!(format("select 1; select 2"), "SELECT 1;\n\nSELECT 2;\n");
    }

    #[test]
    fn idempotent() {
        for sql in ["select a,b from t where x=1 and y in (1,2) order by a desc", "insert into t (a) values (1)", "select a::int, b||c from t"] {
            let once = format(sql);
            assert_eq!(format(&once), once, "{sql}");
        }
    }

    #[test]
    fn dollar_quoted_bodies_stay_verbatim() {
        // 美元引用里的关键字 / 分号 / 多字节字符原样保留；没有结束标记时吞到末尾（与 split 一致）
        let out = format("select $$ select  from; 中文 $$, 1");
        assert_eq!(out, "SELECT $$ select  from; 中文 $$,\n  1;\n");
        let tagged = format("do $b$ x $$ y $b$");
        assert_eq!(tagged, "do $b$ x $$ y $b$;\n");
        assert_eq!(format("select $z$ open"), "SELECT $z$ open;\n");
    }

    /// 为什么测：多字符运算符原来只认两字符的那几个，`->>` 被拆成 `->` 和 `>`、`<<` 拆成两个 `<`，
    /// 中间被插空格。用户点「格式化」后 `data->>'name'` 变成 `data -> > 'name'`，再执行就报语法错。
    #[test]
    fn multi_char_operators_are_not_split_apart() {
        assert_eq!(format("select data->>'name' from t where tags @> '{a}'"), "SELECT data ->> 'name'\nFROM t\nWHERE tags @> '{a}';\n");
        assert_eq!(format("select a<<2, b<=>c"), "SELECT a << 2,\n  b <=> c;\n");
        assert_eq!(format("select j#>>'{a,b}'"), "SELECT j #>> '{a,b}';\n");
    }

    /// 为什么测：`1e-5` 原来被切成 `1e`、`-`、`5` 三段，格式化后变成 `1e - 5`，
    /// 执行时 PG 报「trailing junk after numeric literal」，其它库把 `1e` 当列名或算出别的值。
    #[test]
    fn scientific_notation_keeps_its_exponent_sign() {
        assert_eq!(format("select 1e-5, 2.5E+3 from t"), "SELECT 1e-5,\n  2.5E+3\nFROM t;\n");
        // 普通减法不受影响
        assert_eq!(format("select a-5"), "SELECT a - 5;\n");
    }

    /// 为什么测：`X'FF'` 原来格式化成 `X 'FF'`——SQLite / MySQL 把 `X` 当列名报「no such column」；
    /// PG 的 `E'it\'s'` 里的 `\'` 被当成字符串结尾，后半截被拆开插空格，字符串内容被改掉。
    #[test]
    fn prefixed_string_literals_stay_intact() {
        assert_eq!(format("select X'FF', E'it\\'s' from t"), "SELECT X'FF',\n  E'it\\'s'\nFROM t;\n");
        // 普通字符串里的反斜杠不是转义，`'a\'` 照常在第二个引号处结束
        assert_eq!(format("select 'a\\', b"), "SELECT 'a\\',\n  b;\n");
    }

    #[test]
    fn cast_and_concat_operators() {
        assert_eq!(format("select a::int, b||c from t"), "SELECT a::int,\n  b || c\nFROM t;\n");
    }

    /// 为什么测：MySQL / ClickHouse 里 `'it\'s from x'` 是一个字符串。格式化器按 PG 规则在 `\'` 处结束字符串，
    /// 后半截 `s from x` 被当成代码：`from` 被大写并断行，字符串内容被改掉，用户点「格式化」后语句语义变了。
    #[test]
    fn mysql_backslash_escape_keeps_string_intact() {
        let sql = "select 'it\\'s from x'";
        for d in [Dialect::Mysql, Dialect::ClickHouse] {
            assert_eq!(format_for(d, sql), "SELECT 'it\\'s from x';\n", "{d:?}");
        }
        // 双引号字符串同样转义；反引号标识符里反斜杠是普通字符
        assert_eq!(format_for(Dialect::Mysql, "select \"a\\\"b from\" from t"), "SELECT \"a\\\"b from\"\nFROM t;\n");
        assert_eq!(format_for(Dialect::Mysql, "select `a\\` from t"), "SELECT `a\\`\nFROM t;\n");
        // PG 行为不变：`'it\'` 在第二个引号处结束，后面的 from 是关键字
        let pg = format_for(Dialect::Postgres, sql);
        assert!(pg.contains("\nFROM"), "{pg}");
        assert_eq!(pg, format(sql));
    }

    /// 为什么测：MySQL / ClickHouse 的 `# …` 是行注释。格式化器不认时，注释里的 `select` 被大写、`from` 被断行，
    /// 注释被拆成几段，后半段变成代码，执行就报语法错。
    #[test]
    fn mysql_hash_comment_is_kept_verbatim() {
        let sql = "select 1 # select 2 from t\nfrom t";
        for d in [Dialect::Mysql, Dialect::ClickHouse] {
            let out = format_for(d, sql);
            assert!(out.contains("# select 2 from t"), "{d:?}: {out}");
            assert_eq!(out, "SELECT 1 # select 2 from t\nFROM t;\n", "{d:?}");
            // 幂等
            assert_eq!(format_for(d, &out), out, "{d:?}");
        }
        // 词紧贴 `#`：`a#c` 里 `#c` 是注释，不并入列名
        let glued = format_for(Dialect::Mysql, "select a# from x\nfrom t");
        assert!(glued.contains("# from x"), "{glued}");
        // 以 `#` 注释收尾时不能再接分号（会被注释吞掉）
        let tail = format_for(Dialect::Mysql, "select 1 # tail");
        assert_eq!(tail, "SELECT 1 # tail\n");
    }

    /// 为什么测：PG 里 `#` 是运算符（`#>>`、`#-`、按位异或），不能当注释；方言参数不能改变 PG 的既有行为。
    #[test]
    fn postgres_hash_is_not_a_comment() {
        let sql = "select 1 # select 2 from t\nfrom t";
        let out = format_for(Dialect::Postgres, sql);
        assert_eq!(out, format(sql));
        assert!(!out.contains("# select 2 from t"), "{out}");
        assert!(out.contains("SELECT 2"), "{out}");
        assert_eq!(format_for(Dialect::Postgres, "select j#>>'{a,b}'"), "SELECT j #>> '{a,b}';\n");
    }
}
