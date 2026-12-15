//! 补全上下文：光标处该补表名、列名还是关键字；以及 `表别名 → 表名` 的映射。
//!
//! 为什么单独测：补全弹层给错类型（在 FROM 后面推荐列名）或解析不出别名
//! （`o.` 后面什么都不给），用户就会觉得补全"不聪明"而关掉。

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ctx {
    Table,
    /// `qualifier` 为 `o.` 这样的限定前缀（别名或表名）
    Column { qualifier: Option<String> },
    Keyword,
}

fn is_ident(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

const TABLE_KW: [&str; 5] = ["from", "join", "into", "update", "table"];
const COLUMN_KW: [&str; 9] = ["select", "where", "on", "by", "set", "having", "and", "or", "distinct"];

/// 光标前的 SQL → (上下文, 正在输入的前缀)
pub fn context(before: &str) -> (Ctx, String) {
    let s = crate::classify::strip_literals(before);
    let chars: Vec<char> = s.chars().collect();
    let mut start = chars.len();
    while start > 0 && is_ident(chars[start - 1]) {
        start -= 1;
    }
    let prefix: String = chars[start..].iter().collect();
    if start > 0 && chars[start - 1] == '.' {
        let mut q_end = start - 1;
        let mut q_start = q_end;
        while q_start > 0 && is_ident(chars[q_start - 1]) {
            q_start -= 1;
        }
        q_end = q_end.max(q_start);
        let q: String = chars[q_start..q_end].iter().collect();
        if !q.is_empty() {
            return (Ctx::Column { qualifier: Some(q) }, prefix);
        }
    }
    let head: String = chars[..start].iter().collect::<String>().to_lowercase();
    let words: Vec<&str> = head.split(|c: char| !is_ident(c)).filter(|w| !w.is_empty()).collect();
    for w in words.iter().rev() {
        if TABLE_KW.contains(w) {
            return (Ctx::Table, prefix);
        }
        if COLUMN_KW.contains(w) {
            return (Ctx::Column { qualifier: None }, prefix);
        }
    }
    (Ctx::Keyword, prefix)
}

const NOT_ALIAS: [&str; 20] = ["where", "on", "join", "left", "right", "inner", "outer", "full", "cross", "natural", "group", "order", "having", "limit", "union", "using", "set", "values", "select", "offset"];

fn tokens(s: &str) -> Vec<String> {
    let mut out = vec![];
    let mut cur = String::new();
    for c in s.chars() {
        if is_ident(c) || c == '.' {
            cur.push(c);
        } else {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            if c == ',' || c == '(' || c == ')' {
                out.push(c.to_string());
            }
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// 扫描 FROM / JOIN 后的 `表 [AS] 别名`
pub fn aliases(sql: &str) -> HashMap<String, String> {
    let toks = tokens(&crate::classify::strip_literals(sql));
    let mut map = HashMap::new();
    let mut i = 0;
    while i < toks.len() {
        let w = toks[i].to_lowercase();
        i += 1;
        if w != "from" && w != "join" {
            continue;
        }
        loop {
            let Some(table) = toks.get(i) else { break };
            if table == "(" || table == ")" || table == "," {
                break;
            }
            i += 1;
            let mut alias = table.clone();
            if let Some(n) = toks.get(i) {
                if n.eq_ignore_ascii_case("as") {
                    if let Some(a) = toks.get(i + 1) {
                        alias = a.clone();
                        i += 2;
                    }
                } else if !NOT_ALIAS.contains(&n.to_lowercase().as_str()) && !matches!(n.as_str(), "," | "(" | ")") {
                    alias = n.clone();
                    i += 1;
                }
            }
            map.insert(alias, table.clone());
            if toks.get(i).map(String::as_str) == Some(",") {
                i += 1;
                continue;
            }
            break;
        }
    }
    map
}

/// 按前缀过滤并排序（前缀匹配优先，其次包含匹配），大小写不敏感
pub fn rank(prefix: &str, items: &[String]) -> Vec<String> {
    let p = prefix.to_lowercase();
    let mut pre: Vec<&String> = vec![];
    let mut inc: Vec<&String> = vec![];
    for it in items {
        let l = it.to_lowercase();
        if l.starts_with(&p) {
            pre.push(it);
        } else if l.contains(&p) {
            inc.push(it);
        }
    }
    let key = |s: &&String| (s.len(), s.to_lowercase());
    pre.sort_by_key(key);
    inc.sort_by_key(key);
    pre.into_iter().chain(inc).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_from_and_join_suggests_tables() {
        assert_eq!(context("select * from "), (Ctx::Table, String::new()));
        assert_eq!(context("select * from us"), (Ctx::Table, "us".into()));
        assert_eq!(context("select * from a join or"), (Ctx::Table, "or".into()));
        assert_eq!(context("insert into "), (Ctx::Table, String::new()));
        assert_eq!(context("update us"), (Ctx::Table, "us".into()));
    }

    #[test]
    fn select_where_on_suggest_columns() {
        assert_eq!(context("select "), (Ctx::Column { qualifier: None }, String::new()));
        assert_eq!(context("select id, na"), (Ctx::Column { qualifier: None }, "na".into()));
        assert_eq!(context("select * from t where "), (Ctx::Column { qualifier: None }, String::new()));
        assert_eq!(context("select * from t order by cr"), (Ctx::Column { qualifier: None }, "cr".into()));
    }

    #[test]
    fn dot_qualifier_switches_to_that_tables_columns() {
        assert_eq!(context("select o."), (Ctx::Column { qualifier: Some("o".into()) }, String::new()));
        assert_eq!(context("select * from t where u.na"), (Ctx::Column { qualifier: Some("u".into()) }, "na".into()));
    }

    #[test]
    fn strings_and_comments_do_not_confuse_context() {
        assert_eq!(context("select * from t where a = 'from ' and ").0, Ctx::Column { qualifier: None });
        assert_eq!(context("select 1 -- from \n, ").0, Ctx::Column { qualifier: None });
    }

    #[test]
    fn empty_input_suggests_keywords() {
        assert_eq!(context("").0, Ctx::Keyword);
        assert_eq!(context("sel"), (Ctx::Keyword, "sel".into()));
    }

    #[test]
    fn alias_extraction() {
        let a = aliases("select * from orders o join customers as c on c.id=o.cid left join items i2 on 1=1 where x in (select 1 from tags)");
        assert_eq!(a.get("o").map(String::as_str), Some("orders"));
        assert_eq!(a.get("c").map(String::as_str), Some("customers"));
        assert_eq!(a.get("i2").map(String::as_str), Some("items"));
        assert_eq!(a.get("tags").map(String::as_str), Some("tags")); // 无别名时表名自映射
        assert!(!a.contains_key("where"));
        assert!(!a.contains_key("on"));
    }

    #[test]
    fn non_ascii_identifiers_complete_like_ascii_ones() {
        // 中文 / 日文表名、列名：原来预处理把它们拆成乱码，前缀认不出、别名映射丢失
        assert_eq!(context("select * from 订"), (Ctx::Table, "订".into()));
        assert_eq!(context("select 名字, 年"), (Ctx::Column { qualifier: None }, "年".into()));
        assert_eq!(context("select * from 订单 o where o.状"), (Ctx::Column { qualifier: Some("o".into()) }, "状".into()));
        let a = aliases("select * from 订单 o join 客户 as c on 1=1");
        assert_eq!(a.get("o").map(String::as_str), Some("订单"));
        assert_eq!(a.get("c").map(String::as_str), Some("客户"));
    }

    #[test]
    fn ranking_prefers_prefix_then_contains() {
        let items: Vec<String> = ["created_at", "user_id", "id", "idx_name", "Name"].iter().map(|s| s.to_string()).collect();
        assert_eq!(rank("id", &items), ["id", "idx_name", "user_id"]);
        assert_eq!(rank("NAM", &items), ["Name", "idx_name"]); // 前缀匹配在前，包含匹配在后
        assert_eq!(rank("", &items).len(), 5);
        assert!(rank("zzz", &items).is_empty());
    }
}
