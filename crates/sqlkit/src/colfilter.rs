//! 列值筛选（Excel / Navicat 式的"勾选这一列里的值"）：统计一列里有哪些值，把勾选结果拼成 WHERE 条件（#1 列过滤弹层）。
//!
//! 为什么单独测：条件拼错不会报错，只会悄悄筛出错误的行。最典型的是 NULL——`col NOT IN ('a')` 会把 NULL 行也丢掉
//! （SQL 三值逻辑），用户"排除 a"想看的是除 a 以外的所有行，所以排除模式必须显式把 NULL 补回来。
//! 值里的单引号、MySQL 的反斜杠转义复用 dml::literal，这里不重复实现。无 IO，无 UI 依赖。

use std::collections::HashMap;

use crate::dml::{literal, Lit};
use crate::Dialect;

/// 某一列里的一个不同取值及其出现次数
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// 取值；`Lit::Null` 表示 NULL
    pub lit: Lit,
    /// 列表里显示的文字（NULL 显示为 "NULL"）
    pub label: String,
    pub count: usize,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Tally {
    pub entries: Vec<Entry>,
    /// 不同取值超过上限，只统计了先出现的那些（已有取值的计数仍然继续累加）
    pub truncated: bool,
}

fn label_of(l: &Lit) -> String {
    match l {
        Lit::Null => "NULL".to_string(),
        Lit::Bool(b) => b.to_string(),
        Lit::Int(i) => i.to_string(),
        Lit::Float(f) => f.to_string(),
        Lit::Num(n) => n.clone(),
        Lit::Text(s) => s.clone(),
    }
}

/// 统计取值。最多保留 `cap` 个不同取值，防止几百万行的唯一列撑爆内存和界面。
/// 排序：次数多的在前；次数相同时 NULL 在后，其余按文字升序。
pub fn tally(vals: impl IntoIterator<Item = Lit>, cap: usize) -> Tally {
    // 键里带上"是不是 NULL"，否则文本 "NULL" 会和真正的 NULL 混成一项
    let mut idx: HashMap<(bool, String), usize> = HashMap::new();
    let mut entries: Vec<Entry> = Vec::new();
    let mut truncated = false;
    for v in vals {
        let key = (matches!(v, Lit::Null), label_of(&v));
        match idx.get(&key) {
            Some(&i) => entries[i].count += 1,
            None if entries.len() >= cap => truncated = true,
            None => {
                idx.insert(key.clone(), entries.len());
                entries.push(Entry { lit: v, label: key.1, count: 1 });
            }
        }
    }
    entries.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| matches!(a.lit, Lit::Null).cmp(&matches!(b.lit, Lit::Null)))
            .then_with(|| a.label.cmp(&b.label))
    });
    Tally { entries, truncated }
}

/// 搜索框过滤：不区分大小写的子串匹配，返回命中的下标；空关键字返回全部。
pub fn search(entries: &[Entry], needle: &str) -> Vec<usize> {
    let n = needle.trim().to_lowercase();
    entries.iter().enumerate().filter(|(_, e)| n.is_empty() || e.label.to_lowercase().contains(&n)).map(|(i, _)| i).collect()
}

/// 把勾选的值拼成条件。`exclude` 为真表示"排除这些值"。没勾任何值返回 None。
pub fn condition(d: Dialect, column: &str, picks: &[Lit], exclude: bool) -> Option<String> {
    let col = d.quote_ident(column);
    let has_null = picks.iter().any(|l| matches!(l, Lit::Null));
    let others: Vec<String> = picks.iter().filter(|l| !matches!(l, Lit::Null)).map(|l| literal(d, l)).collect();
    let list = others.join(", ");
    match (exclude, others.is_empty(), has_null) {
        (_, true, false) => None,
        (false, true, true) => Some(format!("{col} IS NULL")),
        (false, false, false) => Some(format!("{col} IN ({list})")),
        (false, false, true) => Some(format!("({col} IN ({list}) OR {col} IS NULL)")),
        (true, true, true) => Some(format!("{col} IS NOT NULL")),
        // NOT IN 会连 NULL 行一起丢掉，用户要的是"除了这些以外的全部"，所以把 NULL 补回来
        (true, false, false) => Some(format!("({col} NOT IN ({list}) OR {col} IS NULL)")),
        (true, false, true) => Some(format!("({col} IS NOT NULL AND {col} NOT IN ({list}))")),
    }
}

/// 和过滤框里已有的条件合并（AND）。已有内容为空时直接用新条件；两边都加括号，避免已有条件里的 OR 串味。
pub fn combine(existing: &str, cond: &str) -> String {
    let e = existing.trim();
    if e.is_empty() { cond.to_string() } else { format!("({e}) AND ({cond})") }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Lit {
        Lit::Text(s.to_string())
    }

    #[test]
    fn tally_counts_and_orders_by_count_then_label() {
        let r = tally(vec![t("b"), t("a"), t("b"), t("c"), t("a"), t("b")], 100);
        let got: Vec<(&str, usize)> = r.entries.iter().map(|e| (e.label.as_str(), e.count)).collect();
        assert_eq!(got, vec![("b", 3), ("a", 2), ("c", 1)]);
        assert!(!r.truncated);
    }

    #[test]
    fn tally_ties_sort_by_label_and_null_last() {
        let r = tally(vec![Lit::Null, t("z"), t("a")], 100);
        let got: Vec<&str> = r.entries.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(got, vec!["a", "z", "NULL"]);
    }

    #[test]
    fn tally_keeps_null_and_text_null_separate() {
        let r = tally(vec![Lit::Null, t("NULL"), Lit::Null], 100);
        assert_eq!(r.entries.len(), 2);
        let null = r.entries.iter().find(|e| e.lit == Lit::Null).unwrap();
        assert_eq!(null.count, 2);
    }

    #[test]
    fn tally_cap_stops_new_values_but_keeps_counting_known_ones() {
        let r = tally(vec![t("a"), t("b"), t("c"), t("a")], 2);
        assert!(r.truncated);
        assert_eq!(r.entries.len(), 2);
        let a = r.entries.iter().find(|e| e.label == "a").unwrap();
        assert_eq!(a.count, 2);
        assert!(r.entries.iter().all(|e| e.label != "c"));
    }

    #[test]
    fn tally_exactly_cap_distinct_is_not_truncated() {
        assert!(!tally(vec![t("a"), t("b")], 2).truncated);
    }

    #[test]
    fn search_is_case_insensitive_substring() {
        let r = tally(vec![t("Alice"), t("bob"), t("Malice")], 100);
        let hit: Vec<&str> = search(&r.entries, " ALI ").into_iter().map(|i| r.entries[i].label.as_str()).collect();
        assert_eq!(hit.len(), 2);
        assert_eq!(search(&r.entries, "").len(), 3);
        assert!(search(&r.entries, "zzz").is_empty());
    }

    #[test]
    fn include_lists_values_with_escaping() {
        let c = condition(Dialect::Postgres, "name", &[t("a"), t("it's")], false);
        assert_eq!(c.as_deref(), Some("\"name\" IN ('a', 'it''s')"));
    }

    #[test]
    fn include_numbers_are_unquoted_and_mysql_uses_backticks() {
        let c = condition(Dialect::Mysql, "id", &[Lit::Int(1), Lit::Int(2)], false);
        assert_eq!(c.as_deref(), Some("`id` IN (1, 2)"));
    }

    #[test]
    fn include_with_null_adds_is_null() {
        let c = condition(Dialect::Sqlite, "x", &[t("a"), Lit::Null], false);
        assert_eq!(c.as_deref(), Some("(\"x\" IN ('a') OR \"x\" IS NULL)"));
        assert_eq!(condition(Dialect::Sqlite, "x", &[Lit::Null], false).as_deref(), Some("\"x\" IS NULL"));
    }

    #[test]
    fn exclude_keeps_null_rows() {
        let c = condition(Dialect::Sqlite, "x", &[t("a")], true);
        assert_eq!(c.as_deref(), Some("(\"x\" NOT IN ('a') OR \"x\" IS NULL)"));
    }

    #[test]
    fn exclude_null_means_not_null() {
        assert_eq!(condition(Dialect::Sqlite, "x", &[Lit::Null], true).as_deref(), Some("\"x\" IS NOT NULL"));
        let c = condition(Dialect::Sqlite, "x", &[t("a"), Lit::Null], true);
        assert_eq!(c.as_deref(), Some("(\"x\" IS NOT NULL AND \"x\" NOT IN ('a'))"));
    }

    #[test]
    fn nothing_picked_gives_no_condition() {
        assert_eq!(condition(Dialect::Postgres, "x", &[], false), None);
        assert_eq!(condition(Dialect::Postgres, "x", &[], true), None);
    }

    #[test]
    fn column_name_with_quote_is_escaped() {
        let c = condition(Dialect::Postgres, "we\"ird", &[Lit::Int(1)], false);
        assert_eq!(c.as_deref(), Some("\"we\"\"ird\" IN (1)"));
    }

    #[test]
    fn combine_wraps_both_sides() {
        assert_eq!(combine("", "a = 1"), "a = 1");
        assert_eq!(combine("  ", "a = 1"), "a = 1");
        assert_eq!(combine("x = 1 OR y = 2", "a IN (1)"), "(x = 1 OR y = 2) AND (a IN (1))");
    }
}
