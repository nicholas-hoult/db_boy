//! 编辑器里的 SQL 补全：表名 / 列名（支持 `别名.`）/ 关键字。
//! 判断"此刻该补什么"的逻辑在 `sqlkit::complete`（有单测）；这里只负责把侧栏缓存的表结构接进编辑器。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use anyhow::Result;
use gpui_kit::component::input::{CompletionProvider, Rope, RopeExt};
use gpui_kit::*;
use lsp_types::{CompletionContext, CompletionItem, CompletionItemKind, CompletionResponse, CompletionTextEdit, InsertReplaceEdit};
use sqlkit::complete::{self, Ctx};

/// 某个连接下当前已知的表和列（小写表名 → 列名）
#[derive(Default, Clone)]
pub struct Catalog {
    pub tables: Vec<String>,
    pub columns: HashMap<String, Vec<String>>,
}

pub struct SqlCompletion {
    pub catalog: Rc<RefCell<Catalog>>,
}

const KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "AND", "OR", "NOT", "IN", "IS NULL", "IS NOT NULL", "LIKE", "BETWEEN", "EXISTS", "GROUP BY", "ORDER BY", "HAVING", "LIMIT", "OFFSET", "JOIN", "LEFT JOIN", "RIGHT JOIN", "INNER JOIN", "FULL JOIN", "CROSS JOIN", "ON", "AS",
    "DISTINCT", "UNION", "UNION ALL", "INSERT INTO", "VALUES", "UPDATE", "SET", "DELETE FROM", "CREATE TABLE", "ALTER TABLE", "DROP TABLE", "CREATE INDEX", "WITH", "CASE", "WHEN", "THEN", "ELSE", "END", "ASC", "DESC", "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "EXPLAIN",
];

fn item(label: &str, kind: CompletionItemKind, range: lsp_types::Range, detail: Option<String>) -> CompletionItem {
    CompletionItem {
        label: label.to_string(),
        kind: Some(kind),
        detail,
        text_edit: Some(CompletionTextEdit::InsertAndReplace(InsertReplaceEdit { new_text: label.to_string(), insert: range, replace: range })),
        ..Default::default()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Table,
    Column,
    Keyword,
}

/// 纯逻辑：给定目录、全文与光标字节偏移，返回 (正在输入的前缀长度, [(建议, 种类, 附注)])。
pub fn suggest(cat: &Catalog, text: &str, offset: usize) -> (usize, Vec<(String, Kind, Option<String>)>) {
    let offset = offset.min(text.len());
    let (ctx, prefix) = complete::context(&text[..offset]);
    let mut items: Vec<(String, Kind, Option<String>)> = vec![];
    match ctx {
        Ctx::Table => items.extend(complete::rank(&prefix, &cat.tables).into_iter().map(|n| (n, Kind::Table, None))),
        Ctx::Column { qualifier } => {
            let aliases = complete::aliases(text);
            let mut pool: Vec<(String, String)> = vec![]; // (列名, 所属表)
            let push_table = |t: &str, pool: &mut Vec<(String, String)>| {
                if let Some(cols) = cat.columns.get(&t.to_lowercase()) {
                    pool.extend(cols.iter().map(|c| (c.clone(), t.to_string())));
                }
            };
            match qualifier {
                Some(q) => {
                    let table = aliases.get(&q).cloned().unwrap_or(q);
                    push_table(&table, &mut pool);
                }
                None => {
                    let mut seen = std::collections::HashSet::new();
                    for t in aliases.values() {
                        if seen.insert(t.to_lowercase()) {
                            push_table(t, &mut pool);
                        }
                    }
                    if pool.is_empty() {
                        let mut all: Vec<&String> = cat.columns.keys().collect();
                        all.sort();
                        for t in all {
                            push_table(t, &mut pool);
                        }
                    }
                }
            }
            let names: Vec<String> = pool.iter().map(|(c, _)| c.clone()).collect();
            let mut seen = std::collections::HashSet::new();
            for name in complete::rank(&prefix, &names) {
                if seen.insert(name.clone()) {
                    let table = pool.iter().find(|(c, _)| *c == name).map(|(_, t)| t.clone());
                    items.push((name, Kind::Column, table));
                }
            }
        }
        Ctx::Keyword => {
            if !prefix.is_empty() {
                let kws: Vec<String> = KEYWORDS.iter().map(|s| s.to_string()).collect();
                items.extend(complete::rank(&prefix, &kws).into_iter().map(|k| (k, Kind::Keyword, None)));
            }
        }
    }
    items.truncate(60);
    (prefix.len(), items)
}

impl CompletionProvider for SqlCompletion {
    fn completions(&self, rope: &Rope, offset: usize, _trigger: CompletionContext, _window: &mut Window, _cx: &mut App) -> Task<Result<CompletionResponse>> {
        let text = rope.to_string();
        let offset = offset.min(text.len());
        let (plen, found) = suggest(&self.catalog.borrow(), &text, offset);
        let range = lsp_types::Range::new(rope.offset_to_position(offset - plen), rope.offset_to_position(offset));
        let items = found
            .into_iter()
            .map(|(label, k, detail)| {
                item(
                    &label,
                    match k {
                        Kind::Table => CompletionItemKind::STRUCT,
                        Kind::Column => CompletionItemKind::FIELD,
                        Kind::Keyword => CompletionItemKind::KEYWORD,
                    },
                    range,
                    detail,
                )
            })
            .collect();
        Task::ready(Ok(CompletionResponse::Array(items)))
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        new_text.chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '.')
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cat() -> Catalog {
        let mut c = Catalog::default();
        c.tables = vec!["customers".into(), "orders".into(), "order_items".into()];
        c.columns.insert("customers".into(), vec!["id".into(), "name".into(), "email".into()]);
        c.columns.insert("orders".into(), vec!["id".into(), "customer_id".into(), "amount".into()]);
        c
    }

    fn labels(sql: &str) -> Vec<String> {
        suggest(&cat(), sql, sql.len()).1.into_iter().map(|(l, _, _)| l).collect()
    }

    /// 为什么测：补全给错类型（FROM 后面推荐列名）或解析不出别名，用户会直接觉得"补全不聪明"并关掉它。
    #[::core::prelude::v1::test]
    fn after_from_suggests_matching_tables() {
        assert_eq!(labels("select * from or"), ["orders", "order_items"]);
    }

    #[::core::prelude::v1::test]
    fn alias_dot_suggests_that_tables_columns() {
        let sql = "select o. from orders o join customers c on c.id = o.customer_id";
        let (plen, items) = suggest(&cat(), sql, "select o.".len());
        assert_eq!(plen, 0);
        assert_eq!(items.iter().map(|i| i.0.as_str()).collect::<Vec<_>>(), ["id", "amount", "customer_id"]); // 同类按长度、再按字母
        // 带前缀：光标在 `c.na` 之后
        let sql = "select c.na from orders o join customers c on 1=1";
        let (plen, items) = suggest(&cat(), sql, "select c.na".len());
        assert_eq!(plen, 2);
        assert_eq!(items[0].0, "name");
    }

    #[::core::prelude::v1::test]
    fn unqualified_columns_come_from_all_tables_in_the_query() {
        let l = labels("select  from orders o join customers c on 1=1");
        // select 之后光标在末尾？此处文本以 from 结尾 → 上下文是表；只检查不 panic
        let _ = l;
        let (_, items) = suggest(&cat(), "select i from orders o join customers c on 1=1", "select i".len());
        let names: Vec<_> = items.iter().map(|i| i.0.as_str()).collect();
        assert!(names.contains(&"id"));
        assert_eq!(names.iter().filter(|n| **n == "id").count(), 1, "两张表都有 id，只应出现一次");
    }

    #[::core::prelude::v1::test]
    fn without_a_from_clause_falls_back_to_all_known_columns() {
        let names = labels("select am");
        assert_eq!(names, ["amount", "name"]); // 前缀匹配在前，包含匹配（name 含 am）在后
    }

    #[::core::prelude::v1::test]
    fn keywords_only_after_typing_something() {
        assert!(labels("").is_empty());
        assert!(labels("sel").contains(&"SELECT".to_string()));
    }

    #[::core::prelude::v1::test]
    fn prefix_length_is_in_bytes_of_the_typed_word() {
        let (plen, _) = suggest(&cat(), "select * from cust", "select * from cust".len());
        assert_eq!(plen, 4);
    }

    #[::core::prelude::v1::test]
    fn column_items_carry_their_table_as_detail() {
        let (_, items) = suggest(&cat(), "select amo", "select amo".len());
        assert_eq!(items[0], ("amount".to_string(), Kind::Column, Some("orders".to_string())));
    }
}
