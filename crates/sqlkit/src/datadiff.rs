//! 数据比对：按主键比较两张表的行，找出"只在源里 / 只在目标里 / 同一主键但内容不同"，
//! 并生成把目标改成和源一致的 INSERT / UPDATE / DELETE。
//!
//! 为什么单独测：生成的语句会在目标库上执行。主键配错行会改错数据；漏掉一类差异同步后仍不一致；
//! NULL 与空串、1 与 true、"1" 与 1 这类跨引擎的值表示差异处理错了，会让两张其实一样的表被报出成千上万条差异，
//! 或者把真正的差异当成相同。

use crate::dml::{Lit, literal};
use crate::Dialect;
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq)]
pub struct DataTable {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Lit>>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChangedRow {
    /// 主键值（按 `DataDiff::key_ix` 的顺序）
    pub key: Vec<Lit>,
    /// 源 / 目标的整行（列序同 `DataDiff::columns`）
    pub src: Vec<Lit>,
    pub dst: Vec<Lit>,
    /// 内容不同的列（`DataDiff::columns` 的下标）
    pub cols: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct DataDiff {
    /// 双方共有的列（按源的列序）；比较与生成语句只涉及这些列
    pub columns: Vec<String>,
    /// 只有一边有的列，没有参与比较
    pub skipped: Vec<String>,
    /// 主键列在 `columns` 里的下标
    pub key_ix: Vec<usize>,
    pub only_src: Vec<Vec<Lit>>,
    pub only_dst: Vec<Vec<Lit>>,
    pub changed: Vec<ChangedRow>,
    pub same: usize,
}

impl DataDiff {
    pub fn is_identical(&self) -> bool {
        self.only_src.is_empty() && self.only_dst.is_empty() && self.changed.is_empty()
    }
}

/// 主键值的比较形式：数字统一成同一写法（Int 1 与 Float 1.0 与 Bool true 同键），文本保持原样
fn key_part(l: &Lit) -> String {
    match l {
        Lit::Null => "\0".into(),
        Lit::Bool(b) => format!("n{}", *b as i64),
        Lit::Int(i) => format!("n{i}"),
        Lit::Float(f) if f.fract() == 0.0 && f.abs() < 9e15 => format!("n{}", *f as i64),
        Lit::Float(f) => format!("n{f}"),
        Lit::Num(n) => match n.parse::<f64>() {
            Ok(f) if f.is_finite() => key_part(&Lit::Float(f)),
            _ => format!("s{n}"),
        },
        Lit::Text(s) => format!("s{s}"),
    }
}

fn as_num(l: &Lit) -> Option<f64> {
    match l {
        Lit::Bool(b) => Some(*b as i64 as f64),
        Lit::Int(i) => Some(*i as f64),
        Lit::Float(f) => Some(*f),
        Lit::Num(n) => n.parse().ok(),
        _ => None,
    }
}

/// 非主键列的相等：NULL 只等于 NULL；数字之间按数值比；数字与"看起来是数字的文本"也按数值比
/// （MySQL/PG 的 DECIMAL 常以文本返回，SQLite 返回数字）；其余必须完全一致
fn lit_eq(a: &Lit, b: &Lit) -> bool {
    match (a, b) {
        (Lit::Null, Lit::Null) => true,
        (Lit::Null, _) | (_, Lit::Null) => false,
        (Lit::Text(x), Lit::Text(y)) => x == y,
        (Lit::Text(t), n) | (n, Lit::Text(t)) => match (t.trim().parse::<f64>(), as_num(n)) {
            (Ok(x), Some(y)) => x == y,
            _ => false,
        },
        (x, y) => as_num(x) == as_num(y),
    }
}

/// 比较两张表。`key` 是主键列名（大小写不敏感），必须在双方都存在。
/// 错误值是 i18n 键。
pub fn compare(src: &DataTable, dst: &DataTable, key: &[String]) -> Result<DataDiff, &'static str> {
    if key.is_empty() {
        return Err("datadiff.err_no_key");
    }
    let find = |t: &DataTable, name: &str| t.columns.iter().position(|c| c.eq_ignore_ascii_case(name));
    // 共有列按源的列序；用于读取目标行的下标另存
    let mut columns = vec![];
    let (mut s_ix, mut d_ix) = (vec![], vec![]);
    let mut skipped = vec![];
    for (i, c) in src.columns.iter().enumerate() {
        match find(dst, c) {
            Some(j) => {
                columns.push(c.clone());
                s_ix.push(i);
                d_ix.push(j);
            }
            None => skipped.push(c.clone()),
        }
    }
    for c in &dst.columns {
        if find(src, c).is_none() {
            skipped.push(c.clone());
        }
    }
    if columns.is_empty() {
        return Err("datadiff.err_no_common");
    }
    let mut key_ix = vec![];
    for k in key {
        match columns.iter().position(|c| c.eq_ignore_ascii_case(k)) {
            Some(p) => key_ix.push(p),
            None => return Err("datadiff.err_key_missing"),
        }
    }
    let project = |row: &Vec<Lit>, ix: &[usize]| -> Vec<Lit> { ix.iter().map(|&i| row.get(i).cloned().unwrap_or(Lit::Null)).collect() };
    let key_of = |row: &Vec<Lit>| key_ix.iter().map(|&p| key_part(&row[p])).collect::<Vec<_>>().join("\u{1f}");

    let dst_rows: Vec<Vec<Lit>> = dst.rows.iter().map(|r| project(r, &d_ix)).collect();
    let mut by_key: HashMap<String, usize> = HashMap::with_capacity(dst_rows.len());
    for (i, r) in dst_rows.iter().enumerate() {
        if by_key.insert(key_of(r), i).is_some() {
            return Err("datadiff.err_dup_key");
        }
    }
    let mut out = DataDiff { columns: columns.clone(), skipped, key_ix: key_ix.clone(), ..Default::default() };
    let mut matched = vec![false; dst_rows.len()];
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in &src.rows {
        let row = project(r, &s_ix);
        let k = key_of(&row);
        if !seen.insert(k.clone()) {
            return Err("datadiff.err_dup_key");
        }
        match by_key.get(&k) {
            None => out.only_src.push(row),
            Some(&j) => {
                matched[j] = true;
                let cols: Vec<usize> = (0..columns.len()).filter(|&c| !lit_eq(&row[c], &dst_rows[j][c])).collect();
                if cols.is_empty() {
                    out.same += 1;
                } else {
                    out.changed.push(ChangedRow { key: key_ix.iter().map(|&p| row[p].clone()).collect(), src: row, dst: dst_rows[j].clone(), cols });
                }
            }
        }
    }
    out.only_dst = dst_rows.into_iter().zip(matched).filter(|(_, m)| !m).map(|(r, _)| r).collect();
    Ok(out)
}

#[derive(Debug, Clone, Copy)]
pub struct SyncOpts {
    pub insert: bool,
    pub update: bool,
    pub delete: bool,
}

impl Default for SyncOpts {
    fn default() -> Self {
        Self { insert: true, update: true, delete: true }
    }
}

fn where_key(d: Dialect, diff: &DataDiff, row: &[Lit]) -> String {
    diff.key_ix
        .iter()
        .map(|&p| match &row[p] {
            Lit::Null => format!("{} IS NULL", d.quote_ident(&diff.columns[p])),
            v => format!("{} = {}", d.quote_ident(&diff.columns[p]), literal(d, v)),
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// 生成让目标与源一致的语句，顺序：INSERT → UPDATE → DELETE
/// （先补、再改、最后删：中途失败时不会先丢数据）。`table_sql` 是目标表已引用好的名字。
pub fn sync_sql(d: Dialect, table_sql: &str, diff: &DataDiff, opts: SyncOpts) -> Vec<String> {
    let mut out = vec![];
    if opts.insert {
        let cols = diff.columns.iter().map(|c| d.quote_ident(c)).collect::<Vec<_>>().join(", ");
        for r in &diff.only_src {
            let vals = r.iter().map(|v| literal(d, v)).collect::<Vec<_>>().join(", ");
            out.push(format!("INSERT INTO {table_sql} ({cols}) VALUES ({vals});"));
        }
    }
    if opts.update {
        for c in &diff.changed {
            let set = c.cols.iter().map(|&i| format!("{} = {}", d.quote_ident(&diff.columns[i]), literal(d, &c.src[i]))).collect::<Vec<_>>().join(", ");
            out.push(format!("UPDATE {table_sql} SET {set} WHERE {};", where_key(d, diff, &c.dst)));
        }
    }
    if opts.delete {
        for r in &diff.only_dst {
            out.push(format!("DELETE FROM {table_sql} WHERE {};", where_key(d, diff, r)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use Lit::*;

    fn t(cols: &[&str], rows: Vec<Vec<Lit>>) -> DataTable {
        DataTable { columns: cols.iter().map(|s| s.to_string()).collect(), rows }
    }
    fn k(s: &[&str]) -> Vec<String> {
        s.iter().map(|x| x.to_string()).collect()
    }
    fn s(x: &str) -> Lit {
        Text(x.into())
    }

    #[test]
    fn identical_tables_report_no_differences() {
        let a = t(&["id", "name"], vec![vec![Int(1), s("a")], vec![Int(2), s("b")]]);
        let d = compare(&a, &a.clone(), &k(&["id"])).unwrap();
        assert!(d.is_identical());
        assert_eq!(d.same, 2);
    }

    #[test]
    fn finds_rows_only_in_source_only_in_target_and_changed() {
        let src = t(&["id", "name"], vec![vec![Int(1), s("a")], vec![Int(2), s("B")], vec![Int(3), s("c")]]);
        let dst = t(&["id", "name"], vec![vec![Int(1), s("a")], vec![Int(2), s("b")], vec![Int(9), s("z")]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        assert_eq!(d.same, 1);
        assert_eq!(d.only_src, vec![vec![Int(3), s("c")]]);
        assert_eq!(d.only_dst, vec![vec![Int(9), s("z")]]);
        assert_eq!(d.changed.len(), 1);
        assert_eq!(d.changed[0].key, vec![Int(2)]);
        assert_eq!(d.changed[0].cols, vec![1], "只有 name 列不同");
    }

    #[test]
    fn composite_key_rows_match_only_when_every_key_part_matches() {
        let src = t(&["a", "b", "v"], vec![vec![Int(1), Int(1), s("x")], vec![Int(1), Int(2), s("y")]]);
        let dst = t(&["a", "b", "v"], vec![vec![Int(1), Int(2), s("y")], vec![Int(2), Int(1), s("x")]]);
        let d = compare(&src, &dst, &k(&["a", "b"])).unwrap();
        assert_eq!(d.same, 1);
        assert_eq!(d.only_src.len(), 1);
        assert_eq!(d.only_dst.len(), 1);
        assert!(d.changed.is_empty());
    }

    #[test]
    fn column_names_match_case_insensitively_and_unshared_columns_are_skipped() {
        let src = t(&["ID", "Name", "extra_src"], vec![vec![Int(1), s("a"), s("q")]]);
        let dst = t(&["id", "name", "extra_dst"], vec![vec![Int(1), s("a"), s("w")]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        assert!(d.is_identical(), "额外的列不参与比较");
        assert_eq!(d.columns, k(&["ID", "Name"]));
        assert_eq!(d.skipped, k(&["extra_src", "extra_dst"]));
    }

    #[test]
    fn row_order_does_not_matter() {
        let src = t(&["id"], vec![vec![Int(1)], vec![Int(2)]]);
        let dst = t(&["id"], vec![vec![Int(2)], vec![Int(1)]]);
        assert!(compare(&src, &dst, &k(&["id"])).unwrap().is_identical());
    }

    #[test]
    fn duplicate_keys_on_either_side_are_an_error_not_a_guess() {
        let dup = t(&["id"], vec![vec![Int(1)], vec![Int(1)]]);
        let ok = t(&["id"], vec![vec![Int(1)]]);
        assert_eq!(compare(&dup, &ok, &k(&["id"])).unwrap_err(), "datadiff.err_dup_key");
        assert_eq!(compare(&ok, &dup, &k(&["id"])).unwrap_err(), "datadiff.err_dup_key");
    }

    #[test]
    fn missing_or_empty_key_is_rejected() {
        let a = t(&["id"], vec![]);
        let b = t(&["name"], vec![]);
        assert_eq!(compare(&a, &a, &[]).unwrap_err(), "datadiff.err_no_key");
        assert_eq!(compare(&a, &a, &k(&["nope"])).unwrap_err(), "datadiff.err_key_missing");
        assert_eq!(compare(&a, &b, &k(&["id"])).unwrap_err(), "datadiff.err_no_common");
    }

    #[test]
    fn null_equals_only_null_and_never_empty_string() {
        let src = t(&["id", "v"], vec![vec![Int(1), Null], vec![Int(2), Null], vec![Int(3), s("")]]);
        let dst = t(&["id", "v"], vec![vec![Int(1), Null], vec![Int(2), s("")], vec![Int(3), Null]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        assert_eq!(d.same, 1);
        assert_eq!(d.changed.len(), 2);
    }

    #[test]
    fn numbers_compare_by_value_across_engine_representations() {
        // SQLite 的 1 / MySQL 的 true / PG 的 1.0 / DECIMAL 返回的 "1.50" 都应视为相同
        let src = t(&["id", "v"], vec![vec![Int(1), Int(1)], vec![Int(2), Float(1.5)], vec![Int(3), Bool(true)]]);
        let dst = t(&["id", "v"], vec![vec![Float(1.0), Bool(true)], vec![Int(2), s("1.50")], vec![Int(3), Int(1)]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        assert!(d.is_identical(), "{d:?}");
    }

    #[test]
    fn numeric_looking_text_is_not_equal_to_a_different_number_or_plain_text() {
        let src = t(&["id", "v"], vec![vec![Int(1), Int(5)], vec![Int(2), s("abc")]]);
        let dst = t(&["id", "v"], vec![vec![Int(1), s("5.1")], vec![Int(2), Int(0)]]);
        assert_eq!(compare(&src, &dst, &k(&["id"])).unwrap().changed.len(), 2);
    }

    #[test]
    fn text_keys_keep_leading_zeros_distinct() {
        // 文本主键 "007" 与 "7" 是两行，不能被当成数字合并
        let src = t(&["id"], vec![vec![s("007")], vec![s("7")]]);
        let dst = t(&["id"], vec![vec![s("7")]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        assert_eq!(d.same, 1);
        assert_eq!(d.only_src, vec![vec![s("007")]]);
    }

    #[test]
    fn sync_sql_makes_target_match_source_in_a_safe_order() {
        let src = t(&["id", "name"], vec![vec![Int(2), s("it's")], vec![Int(3), s("c")]]);
        let dst = t(&["id", "name"], vec![vec![Int(2), s("b")], vec![Int(9), s("z")]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        let sql = sync_sql(Dialect::Postgres, "\"public\".\"t\"", &d, SyncOpts::default());
        assert_eq!(
            sql,
            vec![
                "INSERT INTO \"public\".\"t\" (\"id\", \"name\") VALUES (3, 'c');".to_string(),
                "UPDATE \"public\".\"t\" SET \"name\" = 'it''s' WHERE \"id\" = 2;".to_string(),
                "DELETE FROM \"public\".\"t\" WHERE \"id\" = 9;".to_string(),
            ]
        );
    }

    #[test]
    fn sync_options_switch_each_kind_off() {
        let src = t(&["id", "v"], vec![vec![Int(1), s("a")], vec![Int(2), s("new")]]);
        let dst = t(&["id", "v"], vec![vec![Int(1), s("old")], vec![Int(3), s("x")]]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        let only = |i, u, de| sync_sql(Dialect::Sqlite, "\"t\"", &d, SyncOpts { insert: i, update: u, delete: de });
        assert_eq!(only(true, false, false).len(), 1);
        assert!(only(true, false, false)[0].starts_with("INSERT"));
        assert!(only(false, true, false)[0].starts_with("UPDATE"));
        assert!(only(false, false, true)[0].starts_with("DELETE"));
        assert!(only(false, false, false).is_empty());
    }

    #[test]
    fn update_sets_only_changed_columns_and_uses_the_full_composite_key() {
        let src = t(&["a", "b", "x", "y"], vec![vec![Int(1), Int(2), s("same"), s("new")]]);
        let dst = t(&["a", "b", "x", "y"], vec![vec![Int(1), Int(2), s("same"), s("old")]]);
        let d = compare(&src, &dst, &k(&["a", "b"])).unwrap();
        let sql = sync_sql(Dialect::Mysql, "`t`", &d, SyncOpts::default());
        assert_eq!(sql, vec!["UPDATE `t` SET `y` = 'new' WHERE `a` = 1 AND `b` = 2;".to_string()]);
    }

    #[test]
    fn mysql_backslashes_are_escaped_in_generated_values() {
        let src = t(&["id", "p"], vec![vec![Int(1), s("C:\\x")]]);
        let dst = t(&["id", "p"], vec![]);
        let d = compare(&src, &dst, &k(&["id"])).unwrap();
        assert_eq!(sync_sql(Dialect::Mysql, "`t`", &d, SyncOpts::default()), vec!["INSERT INTO `t` (`id`, `p`) VALUES (1, 'C:\\\\x');".to_string()]);
    }

    #[test]
    fn identical_tables_generate_no_statements() {
        let a = t(&["id"], vec![vec![Int(1)]]);
        let d = compare(&a, &a.clone(), &k(&["id"])).unwrap();
        assert!(sync_sql(Dialect::Sqlite, "\"t\"", &d, SyncOpts::default()).is_empty());
    }
}
