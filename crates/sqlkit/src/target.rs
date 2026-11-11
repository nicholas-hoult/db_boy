//! 判断一条查询能不能"回写"：只有单表、无聚合/连接的 SELECT 才允许在结果网格里编辑，
//! 并给出要更新的表名。
//!
//! 为什么单独测：判断过宽会让用户在 JOIN / GROUP BY 的结果上"编辑"，UPDATE 会改错行甚至整表；
//! 判断过窄则普通 `SELECT * FROM t` 也不能编辑。

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableRef {
    pub schema: Option<String>,
    pub name: String,
}

fn unquote(s: &str) -> String {
    let t = s.trim();
    for q in ['"', '`'] {
        if t.len() >= 2 && t.starts_with(q) && t.ends_with(q) {
            return t[1..t.len() - 1].replace(&format!("{q}{q}"), &q.to_string());
        }
    }
    t.to_string()
}

/// 把 `a.b` / `"a"."b c"` 这样的标识符串拆成各段（引号内的点不拆）
fn split_ident(s: &str) -> Vec<String> {
    let mut parts = vec![];
    let mut cur = String::new();
    let mut q: Option<char> = None;
    for c in s.chars() {
        match q {
            Some(qc) => {
                cur.push(c);
                if c == qc {
                    q = None;
                }
            }
            None if c == '"' || c == '`' => {
                q = Some(c);
                cur.push(c);
            }
            None if c == '.' => parts.push(std::mem::take(&mut cur)),
            None => cur.push(c),
        }
    }
    parts.push(cur);
    parts.into_iter().map(|p| unquote(&p)).collect()
}

/// 分词：保留带引号的标识符（含 `a."b c"` 这样的限定形式），字符串字面量记为 `'`，注释丢弃。
fn tokens(sql: &str) -> Vec<String> {
    let ch: Vec<char> = sql.chars().collect();
    let mut out = vec![];
    let mut i = 0;
    while i < ch.len() {
        let c = ch[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '-' && ch.get(i + 1) == Some(&'-') {
            while i < ch.len() && ch[i] != '\n' {
                i += 1;
            }
        } else if c == '/' && ch.get(i + 1) == Some(&'*') {
            i += 2;
            while i + 1 < ch.len() && !(ch[i] == '*' && ch[i + 1] == '/') {
                i += 1;
            }
            i += 2;
        } else if c == '\'' {
            i += 1;
            while i < ch.len() {
                if ch[i] == '\'' {
                    if ch.get(i + 1) == Some(&'\'') {
                        i += 2;
                        continue;
                    }
                    break;
                }
                i += 1;
            }
            i += 1;
            out.push("'".into());
        } else if c.is_alphanumeric() || c == '_' || c == '"' || c == '`' || c == '$' {
            // 标识符：由若干 段 以 . 连接，每段是裸词或引号串
            let mut tok = String::new();
            loop {
                if i < ch.len() && (ch[i] == '"' || ch[i] == '`') {
                    let q = ch[i];
                    tok.push(q);
                    i += 1;
                    while i < ch.len() {
                        tok.push(ch[i]);
                        if ch[i] == q {
                            if ch.get(i + 1) == Some(&q) {
                                i += 1;
                                tok.push(q);
                            } else {
                                i += 1;
                                break;
                            }
                        }
                        i += 1;
                    }
                } else {
                    while i < ch.len() && (ch[i].is_alphanumeric() || ch[i] == '_' || ch[i] == '$') {
                        tok.push(ch[i]);
                        i += 1;
                    }
                }
                if i + 1 < ch.len() && ch[i] == '.' && (ch[i + 1].is_alphanumeric() || ch[i + 1] == '_' || ch[i + 1] == '"' || ch[i + 1] == '`') {
                    tok.push('.');
                    i += 1;
                    continue;
                }
                break;
            }
            out.push(tok);
        } else {
            out.push(c.to_string());
            i += 1;
        }
    }
    out
}

pub fn single_table(sql: &str) -> Option<TableRef> {
    let toks = tokens(sql);
    if !toks.first().is_some_and(|t| t.eq_ignore_ascii_case("select")) {
        return None;
    }
    let lower: Vec<String> = toks.iter().map(|t| t.to_ascii_lowercase()).collect();
    // 顶层 FROM
    let mut depth = 0i32;
    let mut from_ix = None;
    for (i, t) in lower.iter().enumerate() {
        match t.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            "from" if depth == 0 => {
                from_ix = Some(i);
                break;
            }
            _ => {}
        }
    }
    let from_ix = from_ix?;
    if lower[..from_ix].iter().any(|t| matches!(t.as_str(), "distinct" | "count" | "sum" | "avg" | "min" | "max" | "group_concat" | "string_agg" | "array_agg")) {
        return None;
    }
    let table = toks.get(from_ix + 1)?;
    if !table.chars().next().is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '"' | '`')) {
        return None; // 子查询 "(" 或逗号等
    }
    let stop = ["where", "order", "limit", "offset", "fetch", "for", ";"];
    let mut i = from_ix + 2;
    if lower.get(i).map(String::as_str) == Some("as") {
        i += 2;
    } else if lower.get(i).is_some_and(|t| {
        let reserved = ["join", "inner", "left", "right", "full", "cross", "natural", "group", "having", "union", "intersect", "except", "using"];
        !stop.contains(&t.as_str()) && !reserved.contains(&t.as_str()) && t.chars().next().is_some_and(|c| c.is_alphanumeric() || c == '_')
    }) {
        i += 1;
    }
    let mut depth = 0i32;
    for t in &lower[i.min(lower.len())..] {
        match t.as_str() {
            "(" => depth += 1,
            ")" => depth -= 1,
            "," | "join" | "inner" | "left" | "right" | "full" | "cross" | "natural" | "group" | "having" | "union" | "intersect" | "except" | "using" if depth == 0 => return None,
            _ => {}
        }
    }
    let parts = split_ident(table);
    match parts.as_slice() {
        [n] if !n.is_empty() => Some(TableRef { schema: None, name: n.clone() }),
        [s, n] if !n.is_empty() => Some(TableRef { schema: Some(s.clone()), name: n.clone() }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(sql: &str) -> Option<(Option<String>, String)> {
        single_table(sql).map(|r| (r.schema, r.name))
    }

    #[test]
    fn plain_single_table_selects_are_editable() {
        assert_eq!(t("SELECT * FROM orders LIMIT 1000"), Some((None, "orders".into())));
        assert_eq!(t("select a, b from public.users where id > 3 order by a"), Some((Some("public".into()), "users".into())));
        assert_eq!(t("select * from \"My Table\";"), Some((None, "My Table".into())));
        assert_eq!(t("select * from `db`.`t`"), Some((Some("db".into()), "t".into())));
        assert_eq!(t("select * from orders o where o.id = 1"), Some((None, "orders".into())));
        assert_eq!(t("select * from orders as o"), Some((None, "orders".into())));
    }

    #[test]
    fn joins_aggregates_and_subqueries_are_not_editable() {
        assert_eq!(t("select * from a join b on a.id=b.id"), None);
        assert_eq!(t("select * from a, b"), None);
        assert_eq!(t("select * from a left join b using (id)"), None);
        assert_eq!(t("select k, count(*) from t group by k"), None);
        assert_eq!(t("select count(*) from t"), None);
        assert_eq!(t("select distinct a from t"), None);
        assert_eq!(t("select * from (select 1) x"), None);
        assert_eq!(t("select * from a union select * from b"), None);
    }

    #[test]
    fn non_select_statements_are_not_editable() {
        assert_eq!(t("delete from t"), None);
        assert_eq!(t("with x as (select 1) select * from x"), None);
        assert_eq!(t("show tables"), None);
    }

    #[test]
    fn keywords_in_strings_do_not_count() {
        assert_eq!(t("select * from t where note = 'a join b'"), Some((None, "t".into())));
    }
}
